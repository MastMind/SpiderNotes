Artifacts:
- Linux: `.deb` (x86_64 / aarch64), `.AppImage` (x86_64)
- Windows: `.msi` + Setup `.exe` (x86_64 / i686), Setup `.exe` (aarch64)
- macOS: `.dmg` (universal: Intel + Apple Silicon)
- Android: universal `.apk` (all ABIs)
- `spidernotes-server-*`: optional relay server (see below)

First run: point the app at a vault folder (empty = default
path). To sync two devices: open **Network & log** (gear) on each,
find the other device, press **Trust**, compare the device IDs,
then **Sync with all trusted**.

**Syncing across subnets / NAT (relay server).** When mDNS cannot
discover devices (different networks, VPN), run `spidernotes-server`
on any always-on machine:
`spidernotes-server --host 0.0.0.0 --port 8788 --secret "…"`
Then in each app: **Network & log → Server sync**, enter the host,
port, a room name and the server secret. Devices that pick the same
room name see each other and sync through the server (rooms are
created on first join, deleted when empty); the sync itself stays
end-to-end encrypted (the server only relays ciphertext and never
sees note contents). Inspect the server with
`nc 127.0.0.1 8789` (rooms / members / stats). mDNS keeps working
in parallel — direct connections always take priority.

This is an alpha — expect rough edges. Back up your vault.
