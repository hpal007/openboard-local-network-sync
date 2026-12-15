# Local Network Sync for OpenBoard

A connector that keeps [OpenBoard](https://github.com/igorsyrbu/openboard) the same on your own
devices. They find each other on the local network or over Tailscale and swap changes directly. No
account, no server, no bucket.

Works on macOS. It should build on Linux, which hasn't been tried. Not for Windows yet.

## Set up

1. Build it (needs Rust): `./build.sh`
2. Add it on each device: `openboard connector add dist/device-sync`, or in Settings › Connectors.
3. On the first device choose **Copy New Key**, paste it as the sync key, and turn the connector on.
4. On the others, paste the same key and turn it on.
5. If macOS asks whether OpenBoard may find devices on your local network, allow it. You can change it
   in System Settings › Privacy & Security › Local Network.

The connector shows as running all the time: it waits for edits and uses next to nothing. **Stop** only
restarts it (OpenBoard starts an always-on connector again); to stop syncing, turn its **On** switch off.

OpenBoard has to be running for a device to sync. An edit takes about two seconds to arrive. A device
that was off catches up when it's back. Devices needn't all be on at once: changes travel through
whichever ones are.

## What it does with your edits

OpenBoard does the merging (`openboard apply`): the newest edit of each field wins, and the one that
lost stays in the task's History. So a title changed here and notes changed there both survive.

- A task deleted on one device is archived on the others.
- A task deleted here and edited there *later* stays, on every device.

## Privacy

- Devices prove they have the key before anything about your board is read or sent, and everything is
  encrypted with it (ChaCha20-Poly1305, new keys for each connection).
- On the network they announce only a random name and a hash that changes every hour.
- On Tailscale it calls only your own devices: not a coworker's, not a shared one, not a tagged server.
- Anyone with the key can read and change your board. OpenBoard keeps it in the Keychain. If it gets
  out, make a new one and paste it on every device.
- Old traffic isn't protected if the key gets out later: someone who recorded it could then read it.

It listens on TCP port 47322.

## Limits

- Devices need the same OpenBoard data format. After an update that changes it, the status line says
  where to update.
- OpenBoard can leave two things different after devices were apart: the order of cards both added to
  one lane, until someone reorders it, and the keys of two projects made with the same key.
- **A board put back from a Time Machine copy, or copied to another computer as a file,** can't sync:
  it would reuse numbers the others have seen. The status line says so. On that device, quit
  OpenBoard, move `OpenBoard.sqlite` (and `-wal`, `-shm`) out of its folder, open OpenBoard again, and
  turn the connector on: it gets everything from the others. Edits made only on the moved file are
  not brought over.

## Tests

They sync throwaway data files with the real `openboard` command, over this computer's own loopback:

```
SAMPLE=…/openboard/samples/sample-data.json cargo test
```

`OPENBOARD` names another `openboard` to use, `RUNS` the number of random rounds, and `STRICT_ORDER=1`
also compares the order of cards.
