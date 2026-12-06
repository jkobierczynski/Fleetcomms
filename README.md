# Fleetcomms

Fleet voice for Star Citizen orgs, separate from Discord, with Discord roles deciding who gets in.

- **Voice** runs through a self-hosted [LiveKit](https://livekit.io) server.
- **Access** comes from the org's Discord server: players log in with Discord, and their Discord roles map to Org admin, Fleet command, Group lead, Member or Guest. Leaving the Discord server removes access straight away.
- **The client** is a single Rust program that sits beside the game (never inside it), so Easy Anti-Cheat has nothing to object to. Today it is a command-line client with push-to-talk; the in-game overlay, HOTAS push-to-talk, groups and chat follow. See [docs/PLAN.md](docs/PLAN.md).

## Run the server

On a VPS with Docker and two DNS names (one for the org server, one for LiveKit):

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
   docker compose exec fleetcomms fleetcomms-server channel "Op Night" "Command net" "Wing Alpha"
   docker compose exec fleetcomms fleetcomms-server invite --role org_admin --hours 24
   ```

## Use the client

Download `fleetcomms.exe` from the latest CI run (Actions → CI → artifacts), or build it with `cargo build --release -p fleetcomms-client`.

```sh
fleetcomms login --server https://comms.example.org     # Discord sign-in in the browser
fleetcomms redeem --server https://comms.example.org ABCD-EFGH-JKLM-NPQR --name "Ace"   # or an invite code
fleetcomms channels
fleetcomms bind                                         # press your PTT key, mouse or joystick button
fleetcomms join "Op Night/Wing Alpha"                   # hold it to talk (also in-game), q to leave
fleetcomms join "Op Night/Command net" --listen-only    # monitor
fleetcomms invite --role guest --hours 48               # Fleet command and Org admins
```

`fleetcomms bind` saves a push-to-talk button that works while the game has focus: any keyboard key, the middle or side mouse buttons, or any joystick, throttle or pedal button (VIRPIL and VKB buttons above 32 included). `bind --add` adds a second one, `bind --show` lists them, `bind --clear` removes them. Without a binding, `join` falls back to a terminal key (`--ptt space`) that only works while the terminal has focus. The input thread only reacts to the bound buttons; nothing else is logged or stored.

While you are in a room, a small click-through roster sits in a corner of the screen, on top of the game: everyone in the room, with the people talking (you included, while you hold PTT) highlighted in green. Run Star Citizen in **borderless windowed** mode; nothing can be drawn over exclusive fullscreen. Settings live in `client.toml` (in `%APPDATA%\Fleetcomms\fleetcomms\config`):

```sh
fleetcomms overlay --x 1500 --y 300       # exact position in screen pixels (0,0 = main screen top-left)
fleetcomms overlay --corner top-right     # or snap to a corner
fleetcomms overlay --opacity 0.6          # 1.0 solid, down to 0.2 very see-through
fleetcomms overlay --hide-from-capture true   # keep it out of screenshots and streams
fleetcomms overlay --enabled false        # switch it off
```

Each change is saved and shows an 8-second preview, so run it with the game open to place the overlay. The same settings can be edited in `client.toml` under `[overlay]` (`x`, `y`, `corner`, `opacity`, `hide_from_capture`, `enabled`). `fleetcomms join ... --no-overlay` skips it once.

## Develop

```sh
cargo test          # shared types, input bindings and server, including an end-to-end login test against a fake Discord
cargo build -p fleetcomms-client   # needs clang 21+ on Linux for libwebrtc; Windows builds with MSVC
```

Licensed under the GNU GPL v3.
