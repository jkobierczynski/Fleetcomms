# Fleetcomms build plan

Fleetcomms is a voice and chat platform for a Star Citizen org that runs beside
Discord instead of inside it: a self-hosted LiveKit SFU carries the voice, a small
org server decides who may do what based on the member's Discord roles, and a
single Rust executable on each PC provides push-to-talk and an in-game overlay.
The full design is in the project's design document; this file tracks how it
gets built.

## Repository layout

| Path | What it is |
| --- | --- |
| `crates/fleetcomms-proto` | Types shared by server and client: app roles, API requests and responses, key fingerprints. |
| `crates/fleetcomms-server` | Org server (axum + SQLite): Discord login, role mapping, invite codes, sessions, LiveKit tokens, membership bot, audit log. |
| `crates/fleetcomms-client` | Desktop client. Today a command-line program; grows into the overlay app. |
| `deploy/` | Docker Compose for one VPS: LiveKit, org server, Caddy for HTTPS. |
| `.github/workflows/ci.yml` | Tests the server on Linux, builds the client on Windows and uploads `fleetcomms.exe`. |

## Milestones

Steps follow the design's build order. Steps 1 to 4 already beat the current
launcher; steps 5 to 7 make it a real Discord replacement.

### Step 1: LiveKit and a command-line client with push-to-talk — **in this PR**

- [x] Docker Compose for LiveKit, the org server and Caddy on one VPS.
- [x] `fleetcomms join "Op Night/Wing Alpha"`: joins a group's LiveKit room, publishes the microphone muted, unmutes while the PTT key is held.
- [x] Audio through the LiveKit SDK's platform audio (WebRTC audio device module: WASAPI on Windows, with WebRTC echo cancellation, noise suppression and gain control). Remote voices play automatically.
- [x] Roster, join and leave, and active-speaker lines in the terminal.
- [ ] Try it end to end against a real VPS (needs the Discord app, domains and secrets).

### Step 2: Discord login, role mapping, membership bot, invite codes — **in this PR**

- [x] Login flow from the design: browser → org server → Discord consent (`identify`, `guilds.members.read`) → callback on the server → membership check in the org guild only → one-time code to the client's `127.0.0.1` listener, checked against `state` → org session + refresh token.
- [x] Device key: Ed25519 key generated on first login, proven with a signature, bound to the account; fingerprint shown to the user and put in LiveKit participant metadata. A changed key is allowed but audited.
- [x] Discord role ids map to the five app roles in `fleetcomms.toml`; highest wins; unmapped members are refused or get a configurable role.
- [x] Refresh re-checks roles with the bot token, so promotions apply at the next refresh. If Discord is down, the last role snapshot is used.
- [x] Membership bot (serenity gateway): every member event triggers a fresh lookup of that member, serialized per user, so out-of-order events cannot apply stale roles. After a fresh gateway connection all active accounts are reconciled, since Discord does not replay missed events.
- [x] Leaving or being banned disables the account, revokes sessions and removes the user from every LiveKit room. Losing all mapped roles does the same when `unmapped_role` is unset; when it is set (for example `guest`), the member is demoted to that role instead, because they are still in the Discord server.
- [x] Demotions (seen by the bot or at refresh) end the user's other sessions and drop them from voice rooms at once; promotions take effect at the next refresh. Older observations never overwrite newer ones, and a removal is never undone by a membership check that started before it.
- [x] A LiveKit webhook drops a removed account that joins a room with a grant issued before its removal; join grants last 2 minutes.
- [x] Only Discord's "Unknown Member" counts as having left; "Unknown Guild" (a misconfigured guild id or bot) is treated as a failed lookup, never as everyone leaving.
- [x] Invite codes: single use, carry a role and expiry; Fleet command may invite up to Member, Org admins anything. `fleetcomms-server invite --role org_admin` creates break-glass admins from the VPS shell.
- [x] Per-group LiveKit tokens with role-based grants (Guests listen-only unless the group is open to guests; anyone may ask for listen-only to monitor).
- [x] Audit log of logins, role changes, invites, channels and removals, readable by Org admins.
- [ ] Optional RSI handle check (code in the RSI profile bio).

### Step 3: Raw Input and HID push-to-talk — **in progress**

- [x] `fleetcomms-input` crate: a hidden window on its own thread registers Raw Input with `RIDEV_INPUTSINK` for keyboards, mice and HID controllers (joystick, gamepad, multi-axis), so PTT works while the game has focus.
- [x] HID buttons are read with the HID parser (`HidP_GetButtonCaps`, `HidP_GetUsages`), per report id, so devices with more than 32 buttons and several reports work. The first report of each device only sets a baseline.
- [x] Left and right modifiers are distinct; key repeat gives one press; left and right mouse buttons cannot be bound.
- [x] The input thread drops unbound events on the spot; nothing is logged or stored.
- [x] `fleetcomms bind` ("press the button you want", Esc cancels), `--add`, `--show`, `--clear`; bindings in `client.toml`. Several bindings: talking while any is held.
- [ ] Try it in game with a VIRPIL or VKB stick and with Star Citizen in focus.

### Step 4: Overlay roster with speaking indicators — **in progress**

- [x] `fleetcomms-overlay` crate: a layered, click-through, topmost, no-activate tool window on its own thread, drawn with Direct2D/DirectWrite into a per-pixel-alpha bitmap and shown with `UpdateLayeredWindow` (simpler than DirectComposition for a small roster that changes a few times a second). Per-monitor DPI aware; topmost is re-asserted every 2 s.
- [x] Roster with speaking highlights from LiveKit active-speaker events; your own row follows push-to-talk instead of the mic level, since it reacts at once.
- [x] Corner or exact x/y position, opacity (0.2 to 1.0), on/off and `WDA_EXCLUDEFROMCAPTURE` in `client.toml`; `fleetcomms overlay` sets them and shows a preview; `join --no-overlay`. Borderless windowed required.
- [ ] Check it in game: readable, stays on top, never steals focus or clicks.

### Step 5: Groups with per-net PTT and the Fleet command admin panel

Part 1 (server and command line):

- [x] Each member has one group per channel (stored on the server); `POST /voice/plan` returns one LiveKit token per net they may be on, and nothing else. Self-join only into unlocked squad groups, and not out of a group Fleet command put you in.
- [x] Several rooms open at once, one microphone track per room where you may talk: PTT 1 own group, PTT 2 command net (group leads and channel runners), PTT 3 broadcast room of the channel (runners talk, everyone else listens). `fleetcomms bind --net command|broadcast`. Monitored groups (`join --monitor`) are listen-only.
- [x] Channel ownership: Org admins run every channel; an Org admin appoints Fleet command members to run a channel (`fleetcomms commander`). Discord's Group lead role makes someone a lead in whatever group they are in; runners can appoint anyone a lead.
- [x] Runners: add, rename, lock, dissolve groups; set who may monitor and whether guests may talk; assign and move members; appoint leads; mute and kick (leads may mute and kick plain members of their own group). Op templates: save from a channel or from names, apply to a channel. All audited.
- [x] `GET /events` WebSocket pushes plan changes, mutes and kicks; the client re-plans and moves rooms within a second. The server also pulls people out of rooms they may no longer be in and makes muted people listen-only, and the LiveKit webhook applies the same rules to anyone joining with an older grant.
- [x] Overlay: your group's roster, plus anyone talking on another net, tagged (`CMD Ann`, `ALL Fay`, `MON Bob`).
- [ ] Try it with several people: moves, the command net, broadcast, monitors, mute and kick.
- [ ] Monitored groups quieter and panned: the LiveKit Rust SDK 0.12 has no per-track volume or pan yet, so monitors play at full volume for now.
- [ ] Locking a whole channel to invited members.

Part 2:

- [x] `fleetcomms panel <channel>`: an egui window (glow renderer) with a column per group; drag people between columns; per-person menu for lead, mute, unassign, kick and (Org admins) who runs the channel; per-group lock, monitoring, guest talk, rename, dissolve; add groups; save and apply templates. Follows `/events`, so others' changes show within a second.
- [ ] The overlay's interactive mode as a second way into the panel (design doc), with chat in step 6.

### Step 6: Chat groups

Part 1 (server, command line, overlay lines):

- [x] Chat rooms from the design's table: announcements, org, channel, command, group (created and removed with the voice group), ad-hoc and direct. Access in `fleetcomms_proto::chat_access`; guests only get their op's channel chat.
- [x] Messages over the existing `/events` WebSocket to everyone who can read the room; history with paging; people who join a group or ad-hoc chat later see its history from then on.
- [x] Admin tools: pin, delete, slow mode, mute in a chat, retention (hourly clean-up), archive; ad-hoc members add people, creators and Org admins remove them. Audited.
- [x] `fleetcomms chat` (rooms, read, send, dm, new, add, remove, leave, tail and the admin commands). While in voice, the channel's chats and direct messages print in the terminal and show under the overlay roster for 10 seconds.
- [x] Messages are stored in plain text until step 7 brings MLS (done: see step 7 part 2).

Part 2:

- [x] Overlay interactive-mode hotkey for typing (Shift+Enter by default: remove `WS_EX_TRANSPARENT`, take focus, text box; Enter sends, Esc cancels, Tab picks the chat; focus returns to the game). The hotkey is read through Raw Input like push-to-talk; Shift is watched only to recognise the combination.
- [x] Canned HOTAS messages (`fleetcomms chat canned`) and optional text-to-speech for incoming chat (`fleetcomms chat speak`, Windows SAPI voices).
- [x] Chat in the admin panel: chat picker with unread marks, live messages, send, pin, delete, slow mode, archive.
- [ ] Try it in game: the text box takes focus from Star Citizen and gives it back, and Shift+Enter does not also open the game's own chat.

Part 3 (requested after part 2):

- [x] Chat rules per chat for its admins: members may write or only read, members may post pictures, largest picture (1 MB default, 8 MB cap), clear all pictures or all messages; all in the panel and `fleetcomms chat rules / clear`.
- [x] Pictures in chat (PNG, JPEG, GIF, WebP sniffed from their bytes; no SVG), stored with their message, served with `nosniff` and a sandbox CSP; shown in the panel, as a marker in the overlay and terminal.
- [x] Retention and overlay chat time in the panel ("This PC" saves `chat.overlay_secs`).
- [x] Per-channel rule: push-to-talk only (default) or voice activation allowed; members' own voice activation with a threshold and a level test (`fleetcomms voice-activation`), measured with cpal next to the voice engine.
- [x] Away status, shown in the overlay, panel and roster.
- [ ] Try voice activation in game: threshold, hold time and that the meter shares the microphone with the voice engine.

### The app window (after step 6, Jurgen's ask)

- [x] `fleetcomms` without a command opens one window for everyone: sign-in (Discord or invite code), the channel list, the groups with Join / Move here / listen in, the voice card (who is on each net, who speaks, hold-to-talk buttons per net, leave, log), the chat, "I'm away", and Settings (push-to-talk capture per net, voice activation with a live microphone test, overlay corner/opacity/capture/preview, chat read aloud and overlay time).
- [x] People who run the channel get the admin panel's tools in it; members see the groups read-only. Org admins make channels (with a command net and Group 1) and invite codes from the sidebar.
- [x] Voice runs from the window (no terminal): the session reports to the window and takes its input from it.
- [x] One session for the whole app: clones of the API client share the access token and refresh once; a refresh rejected because another Fleetcomms on the PC rotated the token picks up the saved one.
- [x] Started by a double-click on Windows, the console window closes; from a terminal it stays.
- [x] A visible `x` on each message for chat admins (and on your own).
- [x] Microphone and headphone choice (Jurgen's ask): Settings pickers and `fleetcomms devices`, saved by device id with the name as fallback, switched live in voice through PlatformAudio; the voice activation meter listens to the same microphone.

### Step 7: Encryption, signing, updates

Part 1, protection and updates:

- [x] The device key and session are sealed with DPAPI on Windows (current user, with Fleetcomms' own entropy); older plain files are read and sealed on the next write.
- [x] Signed updates: `fleetcomms-release keygen/sign/verify`, an Ed25519 signature over `latest.json` (version, file, size, SHA-256) with a fixed context string; the public key is built into the client from the `FLEETCOMMS_UPDATE_KEY` variable. The updater follows only HTTPS redirects to GitHub, checks signature, size and hash, then moves the running program aside and puts the new one in place; the old one is removed on the next start. "Update to x.y.z" in the app, `fleetcomms update [--check]`.
- [x] Release workflow on `v*` tags: tag must match the Cargo version, optional Authenticode signing with a PFX from secrets, then the signed manifest and the GitHub release.
- [ ] Authenticode certificate: Azure Artifact Signing is open to organizations in the EU but not to individuals (January 2026); the alternatives are SignPath's free signing for open-source projects or a bought certificate.

Part 2, end-to-end encryption:

- [x] MLS (`openmls` 0.9, X25519/AES-128-GCM/Ed25519 suite, the device's own Ed25519 key as the MLS signature key) in the `fleetcomms-mls` crate: one group per chat room and one per voice room (`<room>#<generation>`), device identity `<user id>/<key fingerprint>`.
- [x] The org server is the delivery service (`/mls/...`): it checks key packages against the device key, keeps one key package per room set aside, takes a commit only at the group's current epoch, stores welcomes, and tells members (`Mls` event) what to add and remove: whoever may read the chat or be in the voice room, with the device they signed in with last. A device starts a new generation when nobody else in the group is connected (or nobody answered its request for two minutes).
- [x] The client syncs groups when its events socket opens and on every `Mls` event, under a lock file shared by all Fleetcomms processes on the PC; state and past chat keys are sealed files.
- [x] LiveKit end-to-end encryption of voice with the epoch's voice key (key slot `epoch % 16`; senders switch a second after a change). No key, no voice.
- [x] Chat messages, captions and pictures sealed with the epoch's chat key (AES-256-GCM, bound to room, group and epoch) and stored sealed; the server refuses plain text in an encrypted room. Members read history from their join onward.
- [ ] Test on Windows: voice between two PCs, and someone leaving a group while others talk.

### Security hardening (after step 7, from the security assessment)

- [x] Voice passes cannot publish data messages.
- [x] Updater streams the download to `fleetcomms.new.exe` with a size cap and a running hash; small files (manifest, signature) are capped at 64 KB.
- [x] Rate limits (token buckets per IP for sign-in, per account for the rest, separate buckets for chat and pictures), a cap on event sockets per account, small WebSocket frames and a flood check on inbound socket messages.
- [x] Without a bot, roles are re-checked every 15 minutes with the sign-in's Discord token (sealed in `discord_tokens`, refreshed when it expires); the session ends after 24 hours without an answer from Discord (decided by Jurgen, 2026-12-07).
- [x] Request logs without query strings; expired MLS key packages and welcomes pruned hourly.
- [x] sqlx 0.9 and a `cargo update`; `cargo audit` in CI with documented ignores; Actions pinned to commits, read-only workflow permissions.
- [x] Second assessment, high findings: the server reads each commit (sent as an MLS public message) and checks its adds, removes and sender leaf against the request and its own leaf map before changing members; the welcome must be for exactly the added key packages. Groups made before this are retired (migration 0009) and start their next generation. New chat messages and pictures need the group's current epoch and a sender device in the group.
- [x] Commit signatures (follow-up to the above): the server keeps each group's openmls `PublicGroup` state (`mls_groups.public_state`, from the creator's signed GroupInfo at epoch 0) and verifies every commit with it (signature over content and group context, proposals, update path, parent hashes, tree) before it changes anything; members come from the verified tree. Migration 0010 retires groups without public state. The confirmation tag needs the epoch secret (RFC 9750, section 5.3), so a member that cannot follow a commit asks to rejoin and the room resets after two minutes without an answer.
- [ ] Device approval: a new device is trusted as soon as it signs in. Approving devices from an existing one (or by an admin) needs a design choice.
- [ ] Encrypted database backups and a retention period for chat history.
- [ ] Fuzzing of the parsers (MLS messages, manifests) and an SBOM in releases.
- [ ] Authenticode certificate (see step 7).

## Decisions taken while building

- **Audio stack:** the design names `cpal` plus WebRTC's audio processing. The LiveKit Rust SDK (0.12) now ships `PlatformAudio`, which drives WASAPI through WebRTC's own audio device module with echo cancellation, noise suppression and gain control built in. Step 1 uses it; `cpal` comes back only if step 4 needs raw mic levels the SDK doesn't expose. MMCSS "Pro Audio" registration is still to check against the SDK's audio thread.
- **Session tokens:** HS256 JWTs (10 minutes) whose session id is checked on every request, so revocation is immediate; refresh tokens are single use and stored hashed.
- **Until step 5,** any non-guest may talk in any group; group assignment arrives with the admin panel.
- **Encryption groups trust their members (step 7):** the server names who to add and remove, but the commit that does it is made by a member's device. A member could leave out a removal; it could also just pass the keys on, so this adds nothing a member cannot already do. Each generation starts fresh, so history from an older generation is readable only for devices that kept its keys.
- **Voice passes after removal (decided by Jurgen, 2026-12-06):** no admission gate in front of LiveKit. A removed member could still use a voice pass issued before removal, but passes last 2 minutes and the LiveKit webhook kicks the account within seconds of joining.
- **Linux client builds** need clang 21 because of the prebuilt libwebrtc; CI builds the client on Windows, its target.

## Open questions

- Domains for the org server and LiveKit, and the VPS size (LiveKit wants roughly 1 vCPU per ~50 concurrent voice users).
- Which Discord role ids map to which app roles (fill in `deploy/fleetcomms.toml`).
- Whether members with no mapped role should get Guest or be refused.
