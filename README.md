# Local Network Sync for OpenBoard

A connector that keeps [OpenBoard](https://github.com/igorsyrbu/openboard) the same on your own
devices. They find each other on the local network or over Tailscale and swap changes directly. No
account, no server, no bucket.

Works on macOS. It should build on Linux, which hasn't been tried. Not for Windows yet.

## Set up

1. Build it (needs Rust): `./build.sh`
2. Add it on each device: `openboard connector add dist/device-sync`, or in Settings › Connectors.
3. Turn it on, on both devices. If macOS asks whether OpenBoard may find devices on your local
   network, allow it. You can change it in System Settings › Privacy & Security › Local Network.
4. On each device, press the refresh button beside **Pair with** and pick the other one. Pick it only
   if it has the same six-digit code on both.

Devices have to be on the same network to pair; after that they also sync over Tailscale. To add a
third, pair it with any one that's paired already. Choose **None** to unpair a device.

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
- Paired devices announce only a random name and a hash that changes every hour.
- On Tailscale it calls only your own devices: not a coworker's, not a shared one, not a tagged server.
- The key is made when two devices pair and never shown. Nobody on the network can pair with your
  device unless you pick them. Someone who puts themselves between your devices shows a different code
  on each.
- While a device isn't paired, others on the same network that also run this can see its name. Once
  paired, they can't.
- Anyone with the key can read and change your board. It's kept in an item of its own in the Keychain.
  Choosing None removes it from that device only; to lock a lost device out, choose None on all the
  others and pair them again.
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
