//! Text-to-speech with the Windows speech voices (SAPI `ISpVoice`), on a
//! thread of its own so the caller never waits for speech.

use anyhow::{Result, bail};
use std::sync::mpsc;
use windows::Win32::Media::Speech::{ISpVoice, SPF_ASYNC, SPF_IS_NOT_XML, SpVoice};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::PCWSTR;

pub struct Speaker {
    tx: Option<mpsc::Sender<String>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Speaker {
    fn drop(&mut self) {
        // Closing the queue ends the thread after the current sentence.
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Speaker {
    pub fn start(rate: i32, volume: u16) -> Result<Speaker> {
        let (tx, rx) = mpsc::channel::<String>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let thread = std::thread::Builder::new()
            .name("fleetcomms-speech".into())
            .spawn(move || run(rate, volume, rx, ready_tx))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Speaker {
                tx: Some(tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                bail!("{e}")
            }
            Err(_) => bail!("the speech thread stopped during setup"),
        }
    }

    pub fn say(&self, text: &str) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(text.to_string());
        }
    }
}

fn run(
    rate: i32,
    volume: u16,
    rx: mpsc::Receiver<String>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            let _ = ready.send(Err("could not start COM for speech".into()));
            return;
        }
        let voice: ISpVoice = match CoCreateInstance(&SpVoice, None, CLSCTX_ALL) {
            Ok(v) => v,
            Err(e) => {
                let _ = ready.send(Err(format!("no Windows speech voice: {e}")));
                CoUninitialize();
                return;
            }
        };
        let _ = voice.SetRate(rate);
        let _ = voice.SetVolume(volume);
        let _ = ready.send(Ok(()));
        for text in rx {
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            // Queued: each message is spoken after the previous one. Chat text
            // is never read as SAPI markup.
            let _ = voice.Speak(
                PCWSTR(wide.as_ptr()),
                (SPF_ASYNC.0 | SPF_IS_NOT_XML.0) as u32,
                None,
            );
            // SAPI copies the text before Speak returns, so `wide` can go.
        }
        // Let the last message finish, up to 10 seconds.
        let _ = voice.WaitUntilDone(10_000);
        drop(voice);
        CoUninitialize();
    }
}
