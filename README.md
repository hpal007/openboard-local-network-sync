# Local Network Sync

Syncs your [OpenBoard](https://github.com/igorsyrbu/openboard) boards directly between your own
devices, over the local network or Tailscale. No account, no server, no bucket. Everything is
encrypted with a key that only your paired devices have.

It's an OpenBoard connector: a separate program that uses only the `openboard` command, so the app
itself stays local-only. Needs OpenBoard 0.2.0 or newer. Works on macOS. Linux should work but
hasn't been tried, and there is no Windows version yet.

## What it does

While it's on, each device:

1. **Finds** your other devices with Bonjour (mDNS) on the local network, and over Tailscale if it's
   running.
2. **Sends** what changed since they last met (`openboard changes`).
3. **Receives** what changed there and applies it (`openboard apply`). For each field the newest edit
   wins; the other edits are kept in History.

An edit takes about two seconds to arrive. A device that was off catches up when it's back, and
changes travel through whichever devices are on.

What doesn't sync: app settings, repository paths, claim keys, and each connector's settings and
secrets. These stay on each device.

## Set it up

You need Rust to build it. On each device:

```bash
git clone https://github.com/hpal007/openboard-local-network-sync
cd openboard-local-network-sync
./build.sh
openboard connector add dist/local-network-sync --yes
openboard connector enable local-network-sync
```

Then pair them, on the same network:

1. If macOS asks whether OpenBoard may find devices on your local network, allow it. To change it
   later: System Settings › Privacy & Security › Local Network.
2. On both devices, open Settings › Connectors and press refresh beside **Pair with**.
3. Pick the other device on both, only if both show the same six-digit code.

To add a third device, pair it with any paired one. Choose **None** to unpair a device. Validate says
which devices it reached.

## Good to know

- **Stop only restarts it.** To stop syncing, turn its **On** switch off.
- **OpenBoard has to be open**, or `openboard connector serve` running, on both devices.
- **A task deleted on one device is archived on the others.** If it was edited elsewhere after that,
  it stays on every device.
- **Update OpenBoard on all devices together.** Devices with different data formats don't sync, and
  the status line says which one to update.
- **Two things can stay different** after devices were apart: the order of cards that both added to
  one lane, until someone reorders it, and the keys of two projects made with the same key.
- **A board restored from a backup, or copied from another computer as a file,** can't sync, and the
  status line says so. On that device, quit OpenBoard, move `OpenBoard.sqlite` (and `-wal`, `-shm`)
  out of its folder, open OpenBoard, and turn the connector on. It gets everything from the others;
  edits made only in the moved file are not brought over.
- **Removing or resetting the connector** unpairs this device and deletes its key. The board stays.
- **Lost a device?** Choose None on all the others, then pair them again. That makes a new key.
- **Logs.** `openboard connector log local-network-sync`.

## Security

- Pairing is an X25519 key exchange. The six-digit code is different on each device if someone is in
  between, and nobody can pair unless you pick them.
- Every connection proves both sides have the key before anything about your board is read or sent,
  and uses new ChaCha20-Poly1305 keys.
- The key is in the Keychain (Secret Service on Linux). Anyone who has it can read and change your
  board, and could read traffic they recorded earlier.
- Paired devices announce only a random name and a hash, new every hour. An unpaired one tells its
  name to others on the network that run this.
- On Tailscale it calls only your own devices, not shared or tagged ones.
- It listens on TCP port 47322.

## Test

The tests sync throwaway boards over loopback with the real `openboard` command. They need
OpenBoard's sample data:

```bash
SAMPLE=…/openboard/samples/sample-data.json cargo test
```

`OPENBOARD` names another `openboard` to use, `RUNS` the number of random rounds, and `STRICT_ORDER=1`
also compares the order of cards.
