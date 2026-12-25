# Changelog

All notable changes to SovraiOS are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/). No store release is published yet.

Add entries under **Unreleased** as part of the change that introduces them.

## [Unreleased]

- Match desktop's 60-second QUIC idle timeout, fail in-flight requests immediately when a connection closes or is revoked, split first-byte wait from 8-second inter-chunk stalls, bound endpoint close and initial online head-start to 1.5 seconds, and expose `network_changed`, `relay_connected`, and `rtt_ms` to native iOS and Android apps.

- Phones can distinguish a computer disconnecting them from a network interruption.

- The shared native transport accepts bounded workspace envelopes up to 256 KiB.
  Native iOS and Android callers can explicitly wait up to 70 seconds for an approved
  workspace tool, while ordinary requests retain the existing 8-second stall policy.
  The transport still moves opaque bytes and never replays a request.

### Added

- **Developer mode (Advanced settings).** Shows each connection try, the relay this phone uses
  and a DNS check on the remote screen, with a button to copy them for a bug report.
- **Connects from anywhere, not only the same Wi-Fi.** The transport resolves relay and
  address-lookup hosts with the phone's own DNS (DNS64/NAT64, VPN and Private DNS aware)
  instead of fixed public resolvers that iOS and many mobile networks block, so the phone
  reaches its computer over mobile data or another network through Iroh's encrypted relay.
- **Encrypted relay only (Advanced settings).** Skips direct connections so the phone takes the
  same encrypted relay path a strict network forces; useful for checking a setup away from
  home. The transport also keeps idle connections alive with a QUIC ping every 10 s.
- **Clear connection progress.** While connecting, the remote screen shows each step, how long
  it has been trying, the attempt, the last failure and a countdown with **Try now**; pairing
  shows a ticking elapsed time. Once connected the status says "Connected directly" or
  "Connected through an encrypted relay".
- **Fair-code license and public repository files.** Source is under Sovra's Sustainable
  Use License, word for word the same as SovraHarness, with a Code of
  Conduct, security policy, contributing guide, issue and pull request templates, and a
  documentation index and maintenance guide in the shared Sovra style. Dependabot keeps
  GitHub Actions, npm (outside the Expo SDK pins) and Rust patch releases current.
- Expo SDK 58 / React Native 0.88 app (New Architecture, React Compiler, Expo Router typed routes).
- Pair with Sovra Harness by scanning its QR code, opening its `sovra://remote-control` link, or pasting it.
- Automatic reconnect to the paired computer on open, over Wi-Fi or mobile data (Iroh relay fallback).
- Remote screen: chat composer that types through Sovra's real chat box, Stop, a scaled mirror of
  the Sovra window, an accessible control list, scroll and key buttons.
- Rust turbo module `sovra-remote` (Iroh 1.4.1 QUIC, ALPN `sovra/remote-control/1`) built with
  uniffi-bindgen-react-native.
- Protocol client enforcing Hello sessions, exact sequences, revision-guarded mutations and
  never replaying uncertain input; Jest tests against the desktop's own fixtures.
- Interop tests against the desktop's real `RemoteMesh` endpoint and runtime (`interop/`).
- Sovra theme ported from the desktop design system, light and dark; app icons from the Sovra mark.

### Changed

- **Clearer scanning and pairing.** Scanning says when a code is not a Sovra pairing code or
  may have expired, shows "Code read. Pairing…", and a pairing that does not finish offers
  **Show technical details**. Developer mode also shows the transport's own log.
- **SovraiOS README.** The repository page uses the Sovra README layout: logo, title,
  quick start, data boundaries, development, and guides. Package and crate manifests
  declare `LicenseRef-SustainableUse-1.0`.
- Simpler remote screen for everyone: four tabs — **Chat**, **Chats**, **Skills** and
  **Computer** (pages, picture or list of controls, keyboard keys) — instead of five, with
  plain-language labels, a welcome screen, an instant "sending" bubble, a "Sovra is
  thinking…" line, and good news that fades on its own.
- `/` skills on the phone: typing `/` lists Sovra's skills (read from the desktop's own `/`
  menu), choosing one shows it as a chip with a prompt for what it needs, and the Skills tab
  is the same list, searchable. Skills that open a page (e.g. `/models`) show it.
- Chats tab: search your chats, see every chat (not only the ones on screen on the
  computer), and **Show older chats**.
- Pairing asks for names only if you want to change them; Settings keeps keys and
  connection switches under **Advanced settings** and has a **Done** button.
- Use Sovra's chats from the phone: the Chat tab shows the conversation as native
  bubbles (needs the matching SovraHarness change), and the **Chats** tab lists and opens
  the desktop's chats or starts a new one.
- Sovra's replies render their Markdown on the phone: headings, bold/italic, lists,
  code and tables (a safe subset; links and HTML stay plain text).
- Fill in any box on the computer from the phone: tap a field on the Computer tab
  (a schedule, a group name, a search) and a typing bar types into it.
- The Computer tab has shortcuts to every page in Sovra's sidebar (Team, Artifacts,
  Schedules, Groups, Models, Settings…) and keeps its picture live.
- Chat tab shows the conversation from the computer: the transcript region of a desktop
  screenshot (fetched only while the tab is open, pinch to zoom on iOS), or labelled text
  inside the conversation when screenshots are unavailable.
- Sending a message from any Sovra screen first opens Chat on the computer.

### Fixed

- **A slow connection no longer leaves the phone connected but empty.** The transport gave
  every request 8 seconds in all, so a large reply (the screen snapshot is tens to hundreds
  of kilobytes) was cut off on mobile data or a slow relay and the app showed no chats or
  pages. A request now fails only when nothing arrives for 8 seconds, up to 3 minutes in
  all, matching the time the desktop allows a large reply. An unreachable computer is still
  noticed in 8 seconds.
- **Switching networks recovers.** After a failed try the phone binds a fresh endpoint, so
  moving from Wi-Fi to mobile data no longer leaves it retrying on the old network's sockets.
  A failure now says which half failed: this network reaching the encrypted relay, or the
  computer behind it.
- When the computer can't be reached, the detail under **Open Sovra on your computer** says
  "Your computer took too long to answer." instead of an internal name such as
  `TransportError.Timeout`, matching SovraAndroid.
- `/` skills did nothing from the phone: a lone `/table` only completed the name on the
  computer, and Sovra's "Usage: …" reply was invisible to the phone, which cleared the message.
- The Chats tab only listed the two or three chats on screen on the computer, and could
  not open the others.
- After visiting another page (Skills, Settings…) the Chat tab showed nothing; it now
  brings Sovra's chat back up.
- Text left in Sovra's chat box on the computer (e.g. from a skill) was sent along with
  the phone's message.
- The conversation jumped to the bottom on every refresh while scrolling back.

- A chat message sent while Sovra showed a form could be typed into the form's last box:
  only Sovra's real chat box (multiline, or a composer-like label) counts as the chat box.
- Long replies partly scrolled out of view on the computer were missing from the phone's Chat tab.
- The Screen mirror grew past the window on long pages (e.g. Settings); it now uses the
  screenshot's shape.
- Pairing a different computer while connected to one failed with "Remote control is
  paused": opening the link closed the shared connection mid-pairing.
- The Screen tab could show an old picture after Sovra on the computer had moved on.
- Re-pairing a phone the computer already knows left the computer's code open, pausing
  control (`busy`) until it expired. The phone now hands the code over after Hello so the
  desktop can close it (needs the matching SovraHarness change).
- Messages were typed into Sovra's "Search chats" box instead of the chat composer.
- The phone's Stop button could press "Stop phone control" (or other "Stop …" buttons)
  on the computer; it now matches only Sovra's real stop control.
- iOS builds: pin `libc` to 0.2.189 (0.2.190+ breaks netdev on iOS) and link
  `SystemConfiguration` through the `sovra-remote` config plugin.
