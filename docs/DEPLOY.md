# Install the server safely on a VPS

This guide walks through a fresh Ubuntu 24.04 VPS from start to finish, using the files in [`deploy/`](../deploy). Those files run LiveKit for voice, the org server, and Caddy for HTTPS, all in Docker. Commands marked *on your PC* run on your own Windows machine; everything else runs on the VPS. Replace `comms.example.org` and `livekit.example.org` with your two domains, and `admin` with the user name you pick.

## 1. Before you start

- **A VPS** with 2 vCPU and 4 GB RAM is comfortable. The server image compiles Rust, which needs about 2 GB; with 1–2 GB, add swap as in step 3. Pick a datacenter close to most of your players, such as Frankfurt or Amsterdam for the EU. You need a public IPv4 address and a provider that allows an open UDP port range (Hetzner, OVH, Netcup and DigitalOcean all do).
- **Two DNS names** pointing at the VPS IP with an A record, such as `comms.example.org` (org server) and `livekit.example.org` (voice). Set them up first: Caddy can only get certificates once DNS points at the VPS.
- **A Discord application** at <https://discord.com/developers/applications>. Under OAuth2, add the redirect `https://comms.example.org/auth/discord/callback`, and note the Client ID and Client secret. The bot is optional: without it, roles are re-checked every 15 minutes with each player's own sign-in token. If an admin of your Discord server installs the bot (Bot → enable **Server Members Intent**, invite it with no permissions), role changes apply faster.

## 2. Lock down SSH first

*On your PC* (PowerShell), make a key if you don't have one, and copy it to the VPS:

```powershell
ssh-keygen -t ed25519
type $env:USERPROFILE\.ssh\id_ed25519.pub | ssh root@YOUR_VPS_IP "mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys"
```

Many providers let you paste the public key when you create the VPS, which does the same thing.

On the VPS, as root, make your own user and give it the key:

```sh
adduser admin
usermod -aG sudo admin
rsync --archive --chown=admin:admin ~/.ssh /home/admin
```

Open a **second** terminal and check that `ssh admin@YOUR_VPS_IP` and `sudo -v` both work. Only then turn off passwords and root login:

```sh
sudo tee /etc/ssh/sshd_config.d/10-hardening.conf <<'EOF'
PermitRootLogin no
PasswordAuthentication no
KbdInteractiveAuthentication no
EOF
sudo systemctl restart ssh
```

Keep the working session open until a fresh login succeeds.

## 3. Updates, firewall, swap

```sh
sudo apt update && sudo apt full-upgrade -y
sudo apt install -y unattended-upgrades ufw fail2ban sqlite3 git
sudo dpkg-reconfigure -plow unattended-upgrades   # answer Yes
```

The firewall opens only SSH, HTTPS and the voice ports. Ports 7880 (LiveKit API) and 8080 (org server) stay closed, because Caddy reaches them on 127.0.0.1.

```sh
sudo ufw default deny incoming
sudo ufw default allow outgoing
sudo ufw allow OpenSSH
sudo ufw allow 80/tcp          # Let's Encrypt and the redirect to HTTPS
sudo ufw allow 443/tcp
sudo ufw allow 443/udp         # HTTP/3, optional
sudo ufw allow 7881/tcp        # LiveKit TCP fallback
sudo ufw allow 50000:50200/udp # LiveKit voice
sudo ufw enable
sudo ufw status verbose
```

If your provider also has a cloud firewall in its web panel, open the same ports there.

`docker-compose.yml` uses host networking, so these UFW rules really apply. If you ever change a service to `ports:` mappings, know that Docker skips UFW for published ports.

With less than 4 GB RAM, add swap so the build doesn't run out of memory:

```sh
sudo fallocate -l 2G /swapfile && sudo chmod 600 /swapfile
sudo mkswap /swapfile && sudo swapon /swapfile
echo '/swapfile none swap sw 0 0' | sudo tee -a /etc/fstab
```

## 4. Install Docker

Use Docker's own repository, because Ubuntu's `docker.io` package lags behind:

```sh
curl -fsSL https://get.docker.com -o get-docker.sh
less get-docker.sh          # read it before running it
sudo sh get-docker.sh
```

Don't add your user to the `docker` group: that is the same as root without a password. Use `sudo docker ...` instead.

## 5. Get the code and fill in the config

```sh
sudo mkdir -p /opt/fleetcomms && sudo chown admin: /opt/fleetcomms
git clone https://github.com/jkobierczynski/fleetcomms /opt/fleetcomms
cd /opt/fleetcomms/deploy
cp .env.example .env
cp fleetcomms.example.toml fleetcomms.toml
chmod 600 .env
chmod 640 fleetcomms.toml
```

**Secrets go in `.env`.** Never commit this file or paste it anywhere.

```sh
FLEETCOMMS_TOKEN_SECRET=          # openssl rand -base64 48
FLEETCOMMS_DISCORD_CLIENT_SECRET= # Discord developer portal > OAuth2
FLEETCOMMS_DISCORD_BOT_TOKEN=     # leave empty without a bot
FLEETCOMMS_LIVEKIT_API_SECRET=    # openssl rand -base64 32
```

Run the two `openssl` commands and paste their output. Use a fresh value for each, and never reuse values from a local test setup such as LiveKit's `--dev` keys (`devkey`/`secret`).

**In `fleetcomms.toml`:**

- `public_url = "https://comms.example.org"`.
- Keep `bind = "127.0.0.1:8080"`: only Caddy may talk to the server directly.
- Under `[discord]`, set `client_id`, `guild_id` (your org's Discord server id), and one `[[discord.roles]]` block per real Discord role. Remove the example roles you don't use, and give `org_admin` only to the roles that should really have it.
- Decide on `unmapped_role`: keep `"guest"` to let every member of the Discord server in as a Guest, or delete the line to refuse anyone without a mapped role.
- Under `[livekit]`, set `url = "wss://livekit.example.org"`, and keep `api_url = "http://127.0.0.1:7880"` and `api_key = "fleetcomms"`.
- Under `[limits]`, keep `trust_forwarded_for = true`. Caddy sits in front on the same host, so without it every player would share one rate-limit bucket (Caddy's address). The header is only trusted for requests from 127.0.0.1, so nobody can spoof it from outside.

**In `Caddyfile`**, replace the two example domains with yours. `livekit.yaml` needs no changes.

## 6. Start it

```sh
sudo docker compose up -d --build     # the first build takes 5–15 minutes
sudo docker compose ps
sudo docker compose logs -f           # Ctrl+C stops following
```

Check from your PC:

- `https://comms.example.org/healthz` shows `ok` in a browser, with a valid padlock.
- `https://livekit.example.org` answers `OK`.
- If a certificate fails, look at `sudo docker compose logs caddy`. It is almost always DNS not pointing at the VPS yet, or port 80 closed.

## 7. First admin and first channel

Make a break-glass admin invite (valid for 24 hours) and a channel:

```sh
sudo docker compose exec fleetcomms fleetcomms-server invite --role org_admin --hours 24
sudo docker compose exec fleetcomms fleetcomms-server channel "Op Night" --command-net "Command net" "Wing Alpha" "Wing Bravo"
```

In the app, type `https://comms.example.org`, then sign in with Discord or redeem the invite code. Keep the invite code private: it is a full admin login until it is used or expires.

## 8. Backups

What matters is the SQLite database in the `fleetcomms_data` volume, plus `.env` and `fleetcomms.toml`. The database holds accounts and sealed Discord tokens, so treat backups as secrets.

This nightly backup script is safe to run while the server is up:

```sh
sudo tee /usr/local/bin/fleetcomms-backup <<'EOF'
#!/bin/sh
set -eu
VOL=$(docker volume inspect -f '{{.Mountpoint}}' deploy_fleetcomms_data)
DEST=/var/backups/fleetcomms
mkdir -p "$DEST" && chmod 700 "$DEST"
sqlite3 "$VOL/fleetcomms.db" ".backup '$DEST/fleetcomms-$(date +%F).db'"
cp /opt/fleetcomms/deploy/.env /opt/fleetcomms/deploy/fleetcomms.toml "$DEST/"
find "$DEST" -name 'fleetcomms-*.db' -mtime +14 -delete
EOF
sudo chmod 700 /usr/local/bin/fleetcomms-backup
echo '30 4 * * * root /usr/local/bin/fleetcomms-backup' | sudo tee /etc/cron.d/fleetcomms-backup
sudo /usr/local/bin/fleetcomms-backup && sudo ls -l /var/backups/fleetcomms
```

The volume is called `deploy_fleetcomms_data` because the compose file lives in a folder named `deploy`; `sudo docker volume ls` shows it.

A backup on the same VPS doesn't survive losing the VPS. Also turn on your provider's snapshots or backups, or copy `/var/backups/fleetcomms` elsewhere with an encrypting tool such as `restic`.

**To restore:** run `sudo docker compose stop fleetcomms`, copy the backup over `fleetcomms.db` in the volume (and delete any `fleetcomms.db-wal` and `fleetcomms.db-shm` next to it), then run `sudo docker compose start fleetcomms`.

## 9. Keep it updated

- Ubuntu security updates install themselves (step 3). Reboot when `/var/run/reboot-required` exists.
- To update Fleetcomms:

  ```sh
  cd /opt/fleetcomms && git pull
  cd deploy && sudo docker compose up -d --build
  ```

- To update Caddy and LiveKit: `sudo docker compose pull && sudo docker compose up -d`. LiveKit is pinned in `docker-compose.yml`; raise the version on purpose rather than using `latest`.
- After a `git pull`, check whether `fleetcomms.example.toml` or `.env.example` gained new settings, and copy them into your own files.

## 10. Safety checklist

- [ ] SSH works with the key only; root login and passwords are off.
- [ ] `sudo ufw status` shows only 22, 80, 443, 7881/tcp and 50000–50200/udp.
- [ ] From your PC, `http://YOUR_VPS_IP:8080` and `http://YOUR_VPS_IP:7880` do **not** answer.
- [ ] `.env` is mode `600`, has four fresh secrets, and exists nowhere else except your backups.
- [ ] `trust_forwarded_for = true` under `[limits]`.
- [ ] The role mapping gives `org_admin` only to the people who should have it.
- [ ] A backup ran, and there is a copy or provider snapshot off the VPS.
- [ ] The break-glass invite was used or has expired.
