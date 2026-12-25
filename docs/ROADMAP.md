# Long-term roadmap

Ideas that are not scheduled. The current state and past decisions are in [PLAN.md](PLAN.md).

## 1. Native apps in Swift, with Rust underneath

Goal: SwiftUI front ends (native Apple look and controls) on macOS and iOS, sharing the Rust core.

- **Bridge**: compile the Rust crates as a library and generate Swift bindings with
  [UniFFI](https://mozilla.github.io/uniffi-rs/). `rede-core`, `rede-agent` and `rede-hub` are already separate from
  any UI, so the protocol, security rules and tests stay as they are.
- **Lighter alternative**: keep `rede` running as a service (as the Tauri app already assumes) and let the Swift app be
  only a window that talks to it. Only the visual layer changes.
- **Cost**: the interface is rewritten (the web UI in `crates/rede-app/web` is not reused). It needs Xcode on a Mac.
  The current Big Sur hackintosh only supports an old Xcode and the macOS 11 version of SwiftUI, so this likely
  requires a newer macOS first.
- **Order**: keep Tauri for desktop → expose the Rust core through UniFFI → iPhone app as a *client* → Mac app in Swift.

## 2. iPhone

- **Client first**: browse, search, download and send files. Nothing here needs the background.
- **Sharing the phone's folders, later and with limits**: iOS suspends apps seconds after they leave the screen, so the
  phone would only share while the app is open, only folders chosen with the system picker (security-scoped bookmarks),
  and would show as off otherwise. Keeping it reachable in the background needs Apple push notifications
  (paid developer account, about 99 USD a year, plus a relay server) and is not planned.
- **Building without a Mac**: [xtool](https://github.com/xtool-org/xtool) can build native Swift apps on Linux, but it
  needs an Xcode download from Apple and does not help Tauri. With a free Apple ID an installed app expires after
  7 days; a paid account removes that.
- Until then the hub's web page already works on the phone (view, search, download, send); "Add to Home Screen" makes it
  open like an app.

## 3. Smaller improvements already identified

- Send while the receiver is off (needs the hub to store files; today it only relays).
- Recreate folder structure in the inbox (today the path travels in the file name; it needs a rule change).
- Device-to-device copy done by the hub, so the bytes of "Send to device" do not travel through the app.
- Direct transfers for sends too, not only downloads; QUIC/NAT traversal as in
  [sendme](https://github.com/n0-computer/sendme) / [croc](https://github.com/schollz/croc).
- Per-chunk checksums and resumable uploads, as in [copyparty](https://github.com/9001/copyparty).
- Content hashes (BLAKE3) computed in the background, as in [Syncthing](https://github.com/syncthing/syncthing).
- Reuse connections between files.
- Check that same-name, same-size files in a batch download are really identical (it needs content fingerprints from the agent).
- Retry saved-password sign-in when the hub becomes reachable again, without a manual sign-in.
- Windows hardening noted in PLAN.md (junction swaps between check and open).
- Build the macOS package in CI on a Mac runner, so it does not need a manual build on the hackintosh.
