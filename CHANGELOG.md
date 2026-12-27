# Changelog

## Unreleased
- feature: Locations show their fill order, and remember what a drive holds while it is away
- feature: Adding a location asks for the drive first and suggests `.cache/tidal-rust` on it
- fix: A drive that is away is never refilled elsewhere in the background
- feature: Storage locations: keep saved music on external drives or folders, drag to set the order, switch any off, each with its own size limit
- feature: Download tracks, albums, playlists and mixes; downloads are never removed to make room
- feature: Download mode in the account menu shows only what plays without the network
- security: Saved audio is encrypted with a key kept on this computer; audio saved earlier is converted on first launch
- feature: Now Playing Queue, Similar tracks (artist/track radio and suggestions), and Credits panels in a Liquid Glass pill bar
- feature: Live 1:1 two-finger trackpad swipe between Lyrics and Queue
- feature: Crossfade and volume normalisation, shown in the signal path
- feature: Animated album covers with a Settings toggle
- feature: Bit-depth matching for bit-perfect playback
- feature: Windows and Linux releases, Homebrew cask, and OS-aware download page
- fix: No click on pause, on resume, or when the output changes mid-track
- fix: Resuming, DSP changes and device changes wait for the output to settle, as new tracks do
- perf: Shorter wait after a format change on a MacBook's own speakers
- polish: Liquid Glass on TopBar and Now Playing chrome (`< >`, Search, Debug, Account) with matching frosted fallback
- polish: Adaptive dark ink in Now Playing over bright album backdrops
- polish: Soft 4-side edge fades on Lyrics and Queue scrolling and panel slides
- perf: Smoother 120 Hz rolling lyrics with subpixel text and elastic macOS trackpad scrolling

## v1.2.0 — 2026-11-21
- feature: Pin playlists, albums, and artists to the top of your library
- feature: Edit playlist details and toggle playback anywhere with Space

## v1.1.1 — 2026-11-19
- fix: Show album cover art in macOS Now Playing / Control Center

## v1.1.0 — 2026-11-19
- feature: Built-in upsampler shown in the signal path
- feature: EQ backup and restore
- fix: Keep saved EQs across logout

## v1.0.3 — 2026-11-17
- feature: Over-the-air updates from GitHub Releases
- polish: Guided login steps and macOS installer instructions

## v1.0.2 — 2026-11-17
- feature: Interface zoom, saved window placement, and foreground media keys
- fix: macOS title-bar drag and playback stability fixes

## v0.7.9 — 2026-11-14
- feature: Parametric EQ / DSP, music videos, and feed view
- perf: Lower memory usage with patched Skia renderer
