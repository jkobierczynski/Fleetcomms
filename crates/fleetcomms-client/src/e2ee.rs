//! End-to-end encryption on this device (build step 7).
//!
//! Every chat room and every voice room has an MLS group of the devices that
//! may be in it (the org server works out who, see `fleetcomms_proto::mls`).
//! This module keeps this device's groups in step with the server: it starts
//! groups, catches up on commits, adds and removes the devices the server
//! names, joins from welcomes, and asks to be (re)added. Each epoch of a
//! group gives two keys: one for voice (LiveKit frame encryption) and one for
//! chat (AES-256-GCM, [`fleetcomms_mls::seal`]).
//!
//! Chat keys of past epochs are kept, so messages stay readable after the key
//! changes; voice only needs the current key. Both files (`mls-*.state`,
//! `mls-*.keys`) are sealed like the device key, and a lock file keeps two
//! Fleetcomms processes from changing them at once.

use crate::api::{Api, is_conflict};
use crate::store::{self, FileLock};
use anyhow::{Context, Result, bail};
use fleetcomms_mls::{Device, Purpose, seal};
use fleetcomms_proto::mls::{self, MlsRoomState, MlsWelcome, Sealed};
use fleetcomms_proto::{ChatMessage, b64, unb64};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::broadcast;

/// What sealed text says when it cannot be opened.
pub const UNREADABLE: &str = "[encrypted: sent before this device joined the chat]";

/// The keys of a room's current epoch.
#[derive(Clone)]
pub struct RoomKeys {
    pub group: String,
    pub epoch: u64,
    pub chat: [u8; 32],
    pub voice: [u8; 32],
}

pub struct E2ee {
    identity: String,
    private_key: [u8; 32],
    /// File names, per identity (another account on this PC has its own).
    state_file: String,
    keys_file: String,
    lock_file: String,
    current: Mutex<HashMap<String, RoomKeys>>,
    /// Chat keys by "group@epoch", as in the keys file.
    chat_keys: Mutex<HashMap<String, [u8; 32]>>,
    /// Rooms whose keys changed.
    changed: broadcast::Sender<String>,
}

fn key_name(group: &str, epoch: u64) -> String {
    format!("{group}@{epoch}")
}

impl E2ee {
    /// For the signed-in user and this device's key.
    pub fn new(user_id: &str, key_fingerprint: &str, private_key: [u8; 32]) -> Self {
        let identity = mls::device_identity(user_id, key_fingerprint);
        let tag: String = identity
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        Self {
            identity,
            private_key,
            state_file: format!("mls-{tag}.state"),
            keys_file: format!("mls-{tag}.keys"),
            lock_file: format!("mls-{tag}.lock"),
            current: Mutex::default(),
            chat_keys: Mutex::default(),
            changed: broadcast::channel(64).0,
        }
    }

    /// Rooms whose keys change from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.changed.subscribe()
    }

    /// The room's current keys, if this device has synced it.
    pub fn keys(&self, room: &str) -> Option<RoomKeys> {
        self.current.lock().expect("keys").get(room).cloned()
    }

    // --- chat ---------------------------------------------------------------------

    fn chat_key(&self, sealed: &Sealed) -> Option<[u8; 32]> {
        let name = key_name(&sealed.group, sealed.epoch);
        if let Some(k) = self.chat_keys.lock().expect("keys").get(&name) {
            return Some(*k);
        }
        // Another Fleetcomms on this PC may have learned it since.
        self.load_chat_keys().ok()?;
        self.chat_keys.lock().expect("keys").get(&name).copied()
    }

    fn load_chat_keys(&self) -> Result<()> {
        let Some(bytes) = store::load_secret(&self.keys_file)? else {
            return Ok(());
        };
        let map: HashMap<String, String> = serde_json::from_slice(&bytes)?;
        let mut keys = self.chat_keys.lock().expect("keys");
        for (name, k) in map {
            if let Ok(k) = unb64(&k)
                && let Ok(k) = <[u8; 32]>::try_from(k.as_slice())
            {
                keys.insert(name, k);
            }
        }
        Ok(())
    }

    /// Call with the lock held: merge what is on disk, add `new`, write back.
    fn save_chat_keys(&self, new: &[(String, [u8; 32])]) -> Result<()> {
        if new.is_empty() {
            return Ok(());
        }
        self.load_chat_keys()?;
        let mut keys = self.chat_keys.lock().expect("keys");
        for (name, k) in new {
            keys.insert(name.clone(), *k);
        }
        let map: HashMap<&String, String> = keys.iter().map(|(n, k)| (n, b64(k))).collect();
        store::save_secret(&self.keys_file, &serde_json::to_vec(&map)?)
    }

    /// Seal text (a message or caption) for a room with its current key.
    pub fn seal_text(&self, room: &str, text: &str) -> Option<(String, Sealed)> {
        let k = self.keys(room)?;
        let sealed = Sealed {
            group: k.group,
            epoch: k.epoch,
        };
        let aad = mls::sealed_aad(room, &sealed, "message");
        Some((b64(&seal::seal(&k.chat, text.as_bytes(), &aad)), sealed))
    }

    pub fn seal_picture(&self, room: &str, bytes: &[u8]) -> Option<(Vec<u8>, Sealed)> {
        let k = self.keys(room)?;
        let sealed = Sealed {
            group: k.group,
            epoch: k.epoch,
        };
        let aad = mls::sealed_aad(room, &sealed, "picture");
        Some((seal::seal(&k.chat, bytes, &aad), sealed))
    }

    /// Does this device have the key of a sealed message?
    pub fn can_open(&self, m: &ChatMessage) -> bool {
        m.sealed.as_ref().is_none_or(|s| self.chat_key(s).is_some())
    }

    /// Open a sealed message in place (its body becomes the text); once
    /// only. Returns false when this device does not have the key.
    pub fn open_message(&self, m: &mut ChatMessage) -> bool {
        let Some(sealed) = m.sealed.clone() else {
            return true;
        };
        if m.body.is_empty() {
            // A picture without a caption.
            return true;
        }
        let opened = self.chat_key(&sealed).and_then(|k| {
            let aad = mls::sealed_aad(&m.room_id, &sealed, "message");
            let bytes = unb64(&m.body).ok()?;
            String::from_utf8(seal::open(&k, &bytes, &aad).ok()?).ok()
        });
        match opened {
            Some(text) => {
                // `sealed` stays: the picture, if any, opens with the same key.
                m.body = text;
                true
            }
            None => false,
        }
    }

    /// Open a sealed picture of a room.
    pub fn open_picture(&self, room: &str, sealed: &Sealed, bytes: &[u8]) -> Result<Vec<u8>> {
        let k = self
            .chat_key(sealed)
            .context("this device does not have the key of that picture")?;
        seal::open(&k, bytes, &mls::sealed_aad(room, sealed, "picture"))
    }

    // --- keeping groups in step ---------------------------------------------------

    /// Bring this device's groups for these rooms in step with the server.
    /// Rooms that fail are logged and skipped. Returns the rooms that have
    /// keys now.
    pub async fn sync(&self, api: &mut Api, rooms: &[String]) -> Result<Vec<String>> {
        if rooms.is_empty() {
            return Ok(Vec::new());
        }
        let _lock = FileLock::take(&self.lock_file, Duration::from_secs(60)).await?;
        let state = store::load_secret(&self.state_file)?;
        let mut device = Device::open(&self.identity, &self.private_key, state.as_deref())?;
        let mut run = Run {
            e2ee: self,
            device: &mut device,
            welcomes: None,
            new_keys: Vec::new(),
        };
        let result = run.all(api, rooms).await;
        let new_keys = std::mem::take(&mut run.new_keys);
        // Save whatever was done, even if a room failed.
        store::save_secret(&self.state_file, &device.save())?;
        self.save_chat_keys(&new_keys)?;
        result
    }
}

/// One sync, with the device state loaded and the lock held.
struct Run<'a> {
    e2ee: &'a E2ee,
    device: &'a mut Device,
    welcomes: Option<Vec<MlsWelcome>>,
    new_keys: Vec<(String, [u8; 32])>,
}

impl Run<'_> {
    async fn all(&mut self, api: &mut Api, rooms: &[String]) -> Result<Vec<String>> {
        self.key_packages(api).await?;
        let states = api.mls_status(rooms).await?;
        let listed: HashSet<&str> = states.iter().map(|s| s.room.as_str()).collect();
        // Rooms left out are rooms this device may no longer be in.
        for room in rooms {
            if !listed.contains(room.as_str()) {
                self.leave(room)?;
            }
        }
        let mut ready = Vec::new();
        for st in states {
            let room = st.room.clone();
            match self.room(api, st).await {
                Ok(true) => ready.push(room),
                Ok(false) => {}
                Err(e) => tracing::warn!(room, error = %e, "encryption sync failed"),
            }
        }
        Ok(ready)
    }

    /// Keep enough key packages on the server for others to add this device.
    async fn key_packages(&mut self, api: &mut Api) -> Result<()> {
        let have = api.mls_key_packages().await?.available;
        if have >= mls::KEY_PACKAGE_TARGET / 2 {
            return Ok(());
        }
        let new = (have..mls::KEY_PACKAGE_TARGET)
            .map(|_| self.device.key_package().map(|kp| b64(&kp)))
            .collect::<Result<Vec<_>>>()?;
        api.mls_upload(new).await?;
        Ok(())
    }

    fn leave(&mut self, room: &str) -> Result<()> {
        for g in self.groups_of(room) {
            self.device.forget(&g)?;
        }
        if self
            .e2ee
            .current
            .lock()
            .expect("keys")
            .remove(room)
            .is_some()
        {
            let _ = self.e2ee.changed.send(room.to_string());
        }
        Ok(())
    }

    /// This device's groups of a room (normally one).
    fn groups_of(&self, room: &str) -> Vec<String> {
        self.device
            .groups()
            .filter(|g| mls::parse_group(g).is_some_and(|(r, _)| r == room))
            .map(str::to_string)
            .collect()
    }

    async fn welcome_for(&mut self, api: &mut Api, group: &str) -> Result<Option<MlsWelcome>> {
        if self.welcomes.is_none() {
            self.welcomes = Some(api.mls_welcomes().await?);
        }
        let list = self.welcomes.as_mut().expect("loaded");
        Ok(list
            .iter()
            .position(|w| w.group == group)
            .map(|i| list.swap_remove(i)))
    }

    /// One room. Returns whether it has keys now.
    async fn room(&mut self, api: &mut Api, mut st: MlsRoomState) -> Result<bool> {
        for _ in 0..6 {
            let room = st.room.clone();
            let Some(group) = st.group.clone() else {
                st = self.start(api, &st).await?;
                continue;
            };
            // An older generation of the room is over.
            for g in self.groups_of(&room) {
                if g != group {
                    self.device.forget(&g)?;
                }
            }
            if !self.device.has(&group) {
                if let Some(w) = self.welcome_for(api, &group).await? {
                    match self.device.join(&unb64(&w.welcome)?) {
                        Ok(_) => self.keep_key(&group)?,
                        Err(e) => tracing::warn!(room, error = %e, "could not join from a welcome"),
                    }
                    api.mls_drop_welcome(w.id).await?;
                    st = self.status(api, &room).await?;
                    continue;
                }
                if st.may_reset {
                    st = self.start(api, &st).await?;
                    continue;
                }
                // Ask, and wait to be told (an `Mls` event) that it is done.
                api.mls_request(&room, st.member).await?;
                return Ok(false);
            }
            if !st.member {
                // Taken out (or never confirmed): start again from scratch.
                self.device.forget(&group)?;
                st = self.status(api, &room).await?;
                continue;
            }
            if !self.catch_up(api, &room, &group, st.epoch).await? {
                st = self.status(api, &room).await?;
                continue;
            }
            let pending = api.mls_pending(&room).await?;
            if pending.group != group || pending.epoch != self.device.epoch(&group).unwrap_or(0) {
                st = self.status(api, &room).await?;
                continue;
            }
            if !pending.is_empty() {
                st = self.commit(api, &room, pending).await?;
                continue;
            }
            self.publish(&room, &group)?;
            return Ok(true);
        }
        bail!("the group kept changing; trying again later")
    }

    async fn status(&mut self, api: &mut Api, room: &str) -> Result<MlsRoomState> {
        api.mls_status(&[room.to_string()])
            .await?
            .pop()
            .context("this device may not be in that room any more")
    }

    /// Start the room's group (or its next generation) with only this device.
    async fn start(&mut self, api: &mut Api, st: &MlsRoomState) -> Result<MlsRoomState> {
        let group = st.next_group.clone();
        self.device.forget(&group)?;
        self.device.create(&group)?;
        let info = self.device.group_info(&group)?;
        match api.mls_create(&st.room, &group, &info).await {
            Ok(new) => {
                tracing::info!(room = st.room, group, "started an encryption group");
                self.keep_key(&group)?;
                Ok(new)
            }
            Err(e) => {
                self.device.forget(&group)?;
                if is_conflict(&e) {
                    self.status(api, &st.room).await
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Process the commits since this device's epoch. False when the device
    /// had to drop the group (removed, or its state is broken: it asked to
    /// be added again).
    async fn catch_up(&mut self, api: &mut Api, room: &str, group: &str, to: u64) -> Result<bool> {
        let mut at = self.device.epoch(group).unwrap_or(0);
        if at >= to {
            return Ok(true);
        }
        let commits = match api.mls_commits(room, group, at).await {
            Ok(c) => c,
            Err(e) if is_conflict(&e) => return self.rejoin(api, room, group).await,
            Err(e) => return Err(e),
        };
        for c in commits {
            if c.epoch != at {
                continue;
            }
            match self.device.process(group, &unb64(&c.commit)?) {
                Ok(Some(epoch)) => {
                    at = epoch;
                    self.keep_key(group)?;
                }
                Ok(None) => return Ok(false),
                Err(e) => {
                    tracing::warn!(room, error = %e, "could not follow a commit");
                    return self.rejoin(api, room, group).await;
                }
            }
        }
        Ok(true)
    }

    async fn rejoin(&mut self, api: &mut Api, room: &str, group: &str) -> Result<bool> {
        self.device.forget(group)?;
        api.mls_request(room, true).await?;
        Ok(false)
    }

    async fn commit(
        &mut self,
        api: &mut Api,
        room: &str,
        pending: mls::MlsPending,
    ) -> Result<MlsRoomState> {
        let group = pending.group.clone();
        let mut kps = Vec::new();
        for a in &pending.adds {
            kps.push(unb64(&a.key_package)?);
        }
        let c = self.device.commit(&group, &kps, &pending.removes)?;
        let req = mls::MlsCommitRequest {
            group: group.clone(),
            epoch: c.epoch,
            commit: b64(&c.commit),
            welcome: c.welcome.as_deref().map(b64),
            adds: pending.adds.iter().map(|a| a.key_package_id).collect(),
            removes: pending.removes.clone(),
        };
        match api.mls_commit(room, &req).await {
            Ok(st) => {
                self.device.confirm(&group)?;
                self.keep_key(&group)?;
                Ok(st)
            }
            Err(e) => {
                self.device.discard(&group)?;
                if is_conflict(&e) {
                    self.status(api, room).await
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Remember the chat key of the group's current epoch.
    fn keep_key(&mut self, group: &str) -> Result<()> {
        let (epoch, key) = self.device.key(group, Purpose::Chat)?;
        self.new_keys.push((key_name(group, epoch), key));
        Ok(())
    }

    /// Make the room's current keys available (and say so if they changed).
    fn publish(&mut self, room: &str, group: &str) -> Result<()> {
        let (epoch, chat) = self.device.key(group, Purpose::Chat)?;
        let (_, voice) = self.device.key(group, Purpose::Voice)?;
        self.new_keys.push((key_name(group, epoch), chat));
        self.e2ee
            .chat_keys
            .lock()
            .expect("keys")
            .insert(key_name(group, epoch), chat);
        let keys = RoomKeys {
            group: group.to_string(),
            epoch,
            chat,
            voice,
        };
        let changed = {
            let mut cur = self.e2ee.current.lock().expect("keys");
            let changed = cur
                .get(room)
                .is_none_or(|k| k.group != keys.group || k.epoch != keys.epoch);
            cur.insert(room.to_string(), keys);
            changed
        };
        if changed {
            let _ = self.e2ee.changed.send(room.to_string());
        }
        Ok(())
    }
}

/// The type of a picture, from its first bytes.
pub fn picture_type(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF8") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(room: &str, body: String, sealed: Sealed) -> ChatMessage {
        ChatMessage {
            id: 1,
            room_id: room.into(),
            author_id: "a".into(),
            author_name: "A".into(),
            body,
            at: 0,
            pinned: false,
            picture: None,
            sealed: Some(sealed),
        }
    }

    #[test]
    fn sealed_text_opens_only_in_its_room() {
        let e = E2ee::new("local:1", "ab-cd", [7; 32]);
        assert!(e.seal_text("org", "hi").is_none(), "no keys yet");
        let keys = RoomKeys {
            group: "org#0".into(),
            epoch: 3,
            chat: [1; 32],
            voice: [2; 32],
        };
        e.current.lock().unwrap().insert("org".into(), keys);
        e.chat_keys
            .lock()
            .unwrap()
            .insert(key_name("org#0", 3), [1; 32]);
        let (body, sealed) = e.seal_text("org", "o7 all").unwrap();
        assert_eq!(sealed.epoch, 3);
        let mut m = message("org", body.clone(), sealed.clone());
        assert!(e.open_message(&mut m));
        assert_eq!(m.body, "o7 all");
        // Moved to another room, it does not open.
        let mut moved = message("c_x", body, sealed.clone());
        assert!(!e.open_message(&mut moved));
        let (pic, sealed) = e.seal_picture("org", b"\x89PNG....").unwrap();
        assert_eq!(
            e.open_picture("org", &sealed, &pic).unwrap(),
            b"\x89PNG...."
        );
        assert_eq!(picture_type(b"\x89PNG...."), Some("image/png"));
    }
}
