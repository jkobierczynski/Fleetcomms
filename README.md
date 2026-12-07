# Fleetcomms

Fleet voice for Star Citizen orgs, separate from Discord, with Discord roles deciding who gets in.

- **Voice** runs through a self-hosted [LiveKit](https://livekit.io) server.
- **Access** comes from the org's Discord server: players log in with Discord, and their Discord roles map to Org admin, Fleet command, Group lead, Member or Guest. Leaving the Discord server removes access straight away.
- **The client** is a single Rust program that sits beside the game (never inside it), so Easy Anti-Cheat has nothing to object to. It is one window for players and the people who run ops (voice, chat, groups, settings), with push-to-talk per net (HOTAS buttons included) and an in-game overlay. Everything also works from the command line. See [docs/PLAN.md](docs/PLAN.md).

## Publish a release

Once: make the release key with `cargo run -p fleetcomms-release -- keygen`, put the private half in the repository secret `FLEETCOMMS_UPDATE_SIGNING_KEY` and the public half in the repository variable `FLEETCOMMS_UPDATE_KEY` (Settings → Secrets and variables → Actions). Keep the private half nowhere else.

Then for each release: raise `version` in the top `Cargo.toml`, merge, and push a matching tag (`git tag v0.2.0 && git push origin v0.2.0`). The Release workflow builds `fleetcomms.exe`, signs `latest.json` for the updater and publishes the GitHub release. With the secrets `WINDOWS_CERT_PFX_BASE64` and `WINDOWS_CERT_PASSWORD` set it also signs the program with Authenticode, which quiets Windows SmartScreen.

## Run the server

For a full, step-by-step install on a fresh VPS (SSH hardening, firewall, secrets, TLS, backups and updates), follow [docs/DEPLOY.md](docs/DEPLOY.md). The short version, on a VPS with Docker and two DNS names (one for the org server, one for LiveKit):

1. Create a Discord application at <https://discord.com/developers/applications>:
   - OAuth2: add the redirect `https://<org server domain>/auth/discord/callback`.
   - Bot: create a bot, enable **Server Members Intent**, and invite it to the org's Discord server (no permissions needed).
2. In `deploy/`:
   ```sh
   cp .env.example .env                          # secrets
   cp fleetcomms.example.toml fleetcomms.toml    # guild id, role ids, domains
   # edit Caddyfile with your two domains
   docker compose up -d
   ```
3. Open UDP 50000-50200 and TCP 80, 443 and 7881 in the firewall. Port 7880 stays closed: Caddy proxies it.
4. Create a channel and a break-glass admin:
   ```sh
   docker compose exec fleetcomms fleetcomms-server channel "Op Night" --command-net "Command net" "Wing Alpha" "Wing Bravo"
   docker compose exec fleetcomms fleetcomms-server invite --role org_admin --hours 24
   ```

## Use the app

Download `fleetcomms.exe` from the latest CI run (Actions → CI → artifacts), or build it with `cargo build --release -p fleetcomms-client`, and double-click it.

1. **Sign in.** Type your org's server address and press "Sign in with Discord" (your browser opens), or use an invite code from your org with the name others will see.
2. **Pick a channel** on the left. Each column is a group with the people in it.
3. **Press Join** on your group. "Hold to talk" talks while you hold the mouse button; the people talking light up green. "Move here" changes group, "listen in" hears another group too, "Leave voice" leaves.
4. **Settings** (top right): your microphone and headphones (a change switches at once, also in voice), your push-to-talk buttons (press "Set..." and then the key, mouse or joystick button), voice activation with a microphone test, the in-game overlay's corner and opacity, and chat read aloud.
5. **Chat** is on the right: pick a chat, write, post a picture.

"I'm away" at the top tells everyone you stepped away. People who run a channel see the admin tools in the same window: drag people between groups, the `...` menus, new groups, templates, chat rules, and `x` next to any message to delete it. Org admins make new channels and invite codes on the left.

![The app](docs/app.png)

**Updates.** The app offers "Update to x.y.z" at the top when a newer release is out (or run `fleetcomms update`). Every update is checked against the release key built into the program, then by size and SHA-256, before it replaces anything; restart to use it. Your device key and sign-in are sealed with Windows DPAPI, so the files are useless on another PC or Windows account.

## Use the command line

Every command still works, for scripts and for the terminal. `fleetcomms --help` lists them.

`fleetcomms devices` lists microphones and headphones; `fleetcomms devices --mic "Arctis" --headphones "Arctis"` picks them by part of their name, and `default` goes back to the Windows default.

```sh
fleetcomms login --server https://comms.example.org     # Discord sign-in in the browser
fleetcomms redeem --server https://comms.example.org ABCD-EFGH-JKLM-NPQR --name "Ace"   # or an invite code
fleetcomms channels
fleetcomms bind                                         # press your PTT key, mouse or joystick button
fleetcomms join "Op Night/Wing Alpha"                   # join that group; hold PTT to talk (also in-game), q to leave
fleetcomms join "Op Night" --monitor "Wing Bravo"       # back into your group, and listen to Wing Bravo
fleetcomms join "Op Night" --listen-only
fleetcomms invite --role guest --hours 48               # Fleet command and Org admins
```

### Groups and nets

A channel (one op) has groups. Everyone is in one group of a channel and hears it; on top of that:

| Net | Who talks | Who listens | Push-to-talk |
|---|---|---|---|
| Own group | its members (guests only if the group allows) | its members | `bind` (PTT 1) |
| Command net | group leads and the people who run the channel | the same | `bind --net command` (PTT 2) |
| Broadcast | the people who run the channel | everyone in the channel | `bind --net broadcast` (PTT 3) |
| Monitor | nobody | anyone who asks with `--monitor`, where the group allows it | |

Org admins run every channel; they let Fleet command run one with `fleetcomms commander "Op Night" Fay`. People who run a channel open the admin panel, a window for a second screen:

```sh
fleetcomms panel "Op Night"
```

![Admin panel](docs/admin-panel.png)

Each group is a column. Drag someone between columns to move them, or out of "Not in a group" to assign them. The `...` menu next to a person makes them lead, mutes, takes them out of their group or kicks them; a group's Lock and More buttons lock it, stop monitoring, let guests talk, rename or dissolve it. The top bar adds groups and saves or applies templates. Changes anyone makes show up in the panel within a second. The same things work from the command line:

```sh
fleetcomms roster "Op Night"                            # groups and who is in them
fleetcomms assign "Op Night" Ann "Wing Alpha"           # put someone in a group or move them (live)
fleetcomms lead "Op Night" Ann                          # group lead: also on the command net
fleetcomms group "Op Night/Wing Alpha" --lock           # only assigned members; also --rename, --monitor-allowed false, --dissolve
fleetcomms add-group "Op Night" "Ground team"           # --command-net for the command net
fleetcomms mute "Op Night" Ben                          # listen only; --undo. Group leads may mute their own members
fleetcomms kick "Op Night" Ben                          # out until assigned again; --undo
fleetcomms template save "Mining op" --from "Op Night"  # or: --command-net "Command net" Escort Mining Hauling
fleetcomms template apply "Mining op" "Sunday op"
```

Changes reach everyone's client within a second: a moved member switches rooms on their own, a muted one can only listen, a kicked one leaves.

`fleetcomms bind` saves a push-to-talk button that works while the game has focus: any keyboard key, the middle or side mouse buttons, or any joystick, throttle or pedal button (VIRPIL and VKB buttons above 32 included). `bind --net command` and `bind --net broadcast` set PTT 2 and 3. `bind --add` adds a second button, `bind --show` lists them all, `bind --clear` removes them. Without a binding, `join` falls back to a terminal key (`--ptt space`) that only works while the terminal has focus. The input thread only reacts to the bound buttons; nothing else is logged or stored.

While you are in a channel, a small click-through roster sits in a corner of the screen, on top of the game: everyone in your group, with the people talking (you included, while you hold PTT) highlighted in green, and anyone talking on another net added with a tag (`CMD Ann`, `ALL Fay`). Run Star Citizen in **borderless windowed** mode; nothing can be drawn over exclusive fullscreen. Settings live in `client.toml` (in `%APPDATA%\Fleetcomms\fleetcomms\config`):

```sh
fleetcomms overlay --x 1500 --y 300       # exact position in screen pixels (0,0 = main screen top-left)
fleetcomms overlay --corner top-right     # or snap to a corner
fleetcomms overlay --opacity 0.6          # 1.0 solid, down to 0.2 very see-through
fleetcomms overlay --hide-from-capture true   # keep it out of screenshots and streams
fleetcomms overlay --enabled false        # switch it off
```

Each change is saved and shows an 8-second preview, so run it with the game open to place the overlay. The same settings can be edited in `client.toml` under `[overlay]` (`x`, `y`, `corner`, `opacity`, `hide_from_capture`, `enabled`). `fleetcomms join ... --no-overlay` skips it once.

**Voice activation.** Channels are push-to-talk only unless the people who run them allow voice activation (the panel's "voice activation allowed" box, or `fleetcomms channel-settings "Op Night" --voice-activation on`). Where it is allowed, members who switch it on transmit to their own group while they speak; push-to-talk keeps working for every net.

```sh
fleetcomms voice-activation --test             # shows your microphone level for 15 s, with the threshold marked
fleetcomms voice-activation on --threshold -40 # speech louder than -40 dB opens the mic
fleetcomms voice-activation off
```

**Away.** `fleetcomms away` (and `away off`), the panel's "I'm away" box, or `a` in the `join` window. Everyone sees "away" next to your name in the overlay, the panel and `roster`; voice activation pauses while you are away.

### Chat

Chat follows the voice structure: org-wide announcements and org chat, a chat and a command chat per channel, and a chat per voice group (it goes when the group is dissolved). Members also start ad-hoc groups and send direct messages. Guests only get the channel chat of the op they joined. Chat works without being in voice.

```sh
fleetcomms chat                                          # the chats you can read
fleetcomms chat read "Op Night / Wing Alpha"
fleetcomms chat send "Op Night / Wing Alpha" Ready on pad 3
fleetcomms chat dm Ann Meet at Port Olisar
fleetcomms chat new Wingmen Ann Ben                     # ad-hoc group; also add, remove, leave
fleetcomms chat tail                                     # follow everything live
```

While you are in voice, messages from that channel's chats, your direct messages, ad-hoc groups and the org chats print in the terminal and show under the overlay's roster for 10 seconds. Admins of a chat (Org admins; Fleet command for their channels; group leads for their group chat; the creator of an ad-hoc group) can `chat pin`, `chat delete`, `chat slow`, `chat mute`, `chat retention` and `chat archive`.

In game (while in voice, with the overlay on):

- **Type:** press **Shift+Enter**. The overlay takes focus and shows a text box. Enter sends, Esc cancels, Tab switches chat (your group, command, channel, chats that wrote to you lately, org). It starts on the chat that last wrote to you within two minutes, so replying is Shift+Enter, type, Enter. Focus then goes back to the game. Change the key with `fleetcomms chat hotkey ctrl+t`, `chat hotkey --press` (a joystick button works too) or `chat hotkey off`.
- **Canned messages:** `fleetcomms chat canned add RTB --to group` and press a joystick button; that button then posts "RTB" to your group chat. `--to` is group, command, channel or org. `chat canned` lists them, `chat canned remove 2` removes one. A button does one thing: binding it here takes it off push-to-talk and the other way around.
- **Read aloud:** `fleetcomms chat speak on` reads incoming chat with the Windows voice ("Ann, group: form up on me"). `--rate -10..10` and `--volume 0..100` tune it; your own messages are not read.

The admin panel (`fleetcomms panel`) has the chat on the right: pick a chat, read and write, post pictures, right-click a message or picture to pin or delete it. For the chats you run, "Chat settings" sets whether members may write (off: only admins write, members read), whether members may post pictures (admins always may), the largest picture, slow mode, how long messages are kept, archive, and deletes all pictures or all messages. "This PC" sets how long chat lines stay in your overlay.

Pictures are PNG, JPEG, GIF or WebP (no SVG), checked by their content, up to the chat's limit (1 MB by default, at most 8 MB). In the panel use "Picture..." or drop a file on the window; from the command line:

```sh
fleetcomms chat picture "Op Night / Wing Alpha" route.png Tonight's route
fleetcomms chat save-picture 42 route.png
fleetcomms chat rules "Org chat" --members-write off --member-pictures on --picture-kb 2048
fleetcomms chat clear "Org chat" --pictures                  # or without --pictures: every message
fleetcomms chat overlay-seconds 20                           # how long chat lines stay in the overlay
```

The overlay and the terminal show pictures as "[picture, 19 KB]" with their caption.

### End-to-end encryption

Chat and voice are end-to-end encrypted. Every chat room and every voice room has an MLS group of the devices allowed in it; the org server only passes key packages, commits and welcomes along and never holds a key. Messages, captions and pictures are sealed with the group's chat key before they leave your PC (the server refuses plain text in an encrypted room), and voice frames are encrypted with the group's voice key.

- Keys change whenever someone is added or taken out, so people who lose access cannot read or hear what comes after.
- You read a chat's history from the moment your device joined its group; older messages show as "[encrypted: sent before this device joined the chat]".
- Someone already in the group adds you, automatically, when their Fleetcomms is open. When nobody in it is online, your device starts a fresh group for the room; people who were in the old one are added to the new one when they come online.
- A new PC (or a new device key) joins as a new device: it reads from then on.
- Voice is never sent unencrypted: if a room's key is not there yet, the app says it is waiting for it and joins as soon as it arrives.
- The server keeps each group's public state (its tree, no keys) and verifies every commit against it the way members do: the signature by the sending device, the proposals, the update path and the new tree. Only a commit that passes moves the group on, and the server's member list comes from the verified tree. Commits travel unencrypted for this; they hold no keys. One check needs the group's secret and only members can make it (the confirmation tag); a member's device that cannot follow a commit asks to be added again, and the room starts a new group if nobody answers within two minutes.
- New messages must be sealed with the room's current key by a device that is in the group now; older keys only open older messages.

Group state and old chat keys live next to the device key (`mls-*.state`, `mls-*.keys`), sealed with DPAPI on Windows.

### Server protections

- **Rate limits.** Sign-in and token refresh are limited per IP address; everything else per account, with tighter limits for chat messages and pictures. Past a limit the server answers 429 with `Retry-After`. Each account may hold 8 event sockets at once, and a socket that floods the server is closed. Tune it under `[limits]` in `fleetcomms.toml`; behind Caddy set `trust_forwarded_for = true` so limits apply to the visitor, not to Caddy.
- **Roles stay current without the bot.** With a bot token the server asks Discord at every token refresh. Without one it keeps the Discord token from sign-in (encrypted with a key derived from the token secret) and re-checks roles every 15 minutes. Someone who left the Discord server or lost their role loses access at the next check; if Discord can't be asked for 24 hours, the session ends and they sign in again.
- **Voice passes** allow audio only, no data messages.
- **Logs** hold method and path, never query strings (the events socket carries its token there).
- **Updates** are streamed to `fleetcomms.new.exe` and checked for size and hash as they arrive; nothing replaces the program until the whole file matches the signed manifest.
- **CI** pins every GitHub Action to a commit, gives workflows read-only access (the release job alone may write), and runs `cargo audit`. Advisories that don't reach Fleetcomms are listed with reasons in `.cargo/audit.toml`.

## Develop

```sh
cargo test          # shared types, input bindings, encryption groups and server, including end-to-end login and encryption tests against a fake Discord
cargo build -p fleetcomms-client   # needs clang 21+ on Linux for libwebrtc; Windows builds with MSVC
```

Licensed under the GNU GPL v3.
