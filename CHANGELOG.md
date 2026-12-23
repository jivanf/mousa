# Changelog

## [0.8.1](https://github.com/jivanf/mousa/compare/v0.8.0...v0.8.1) - 2026-12-23

### Fixes and performance

- *(playback)* Bundle Deno to restore YouTube stream preparation (#81)

## [0.8.0](https://github.com/jivanf/mousa/compare/v0.7.6...v0.8.0) - 2026-12-18

### Features

- *(accounts)* Add yt-dlp authentication via OS keyring and MCP (#79)
- *(mcp)* Pace downloads with resume skipping and rate-limit backoff (#78)

### Fixes and performance

- *(playback)* Tolerate minor typos in replacement artist matching (#76)
- *(playback)* Make volume slider updates immediate and bounce-free (#77)
- *(playback)* Retry startup stream preparation (#67)
- *(queue)* Preserve artist credits in queued tracks (#75)
- *(ui)* Unify track lead column dimensions across listings (#74)

## [0.7.6](https://github.com/jivanf/mousa/compare/v0.7.5...v0.7.6) - 2026-12-08

### Fixes and performance

- *(playback)* Retry unavailable track searches with work titles (#71)

## [0.7.5](https://github.com/jivanf/mousa/compare/v0.7.4...v0.7.5) - 2026-12-01

### Fixes and performance

- *(playback)* Verify YouTube streams before loading (#69)

## [0.7.4](https://github.com/jivanf/mousa/compare/v0.7.3...v0.7.4) - 2026-11-28

### Fixes and performance

- *(playback)* Log sanitized yt-dlp failure details (#66)

## [0.7.3](https://github.com/jivanf/mousa/compare/v0.7.2...v0.7.3) - 2026-11-22

### Fixes and performance

- *(ui)* Share Play/Pause across track listings (#64)

## [0.7.2](https://github.com/jivanf/mousa/compare/v0.7.1...v0.7.2) - 2026-11-21

### Fixes and performance

- *(playback)* Trace stream failures across resolver and mpv (#62)

## [0.7.1](https://github.com/jivanf/mousa/compare/v0.7.0...v0.7.1) - 2026-11-18

### Fixes and performance

- *(playback)* Record safe resolver timeout stages (#60)
- *(playback)* Prevent seek floods while scrubbing (#59)

## [0.7.0](https://github.com/jivanf/mousa/compare/v0.6.6...v0.7.0) - 2026-11-17

### Features

- *(playback)* Allow volume adjustment with the mouse wheel (#56)

## [0.6.6](https://github.com/jivanf/mousa/compare/v0.6.5...v0.6.6) - 2026-11-16

### Fixes and performance

- *(accounts)* Diagnose Google OAuth failures (#51)
- *(playback)* Recover interrupted streams (#50)

## [0.6.5](https://github.com/jivanf/mousa/compare/v0.6.4...v0.6.5) - 2026-11-14

### Fixes and performance

- *(playback)* Refresh repaired track state (#48)

## [0.6.4](https://github.com/jivanf/mousa/compare/v0.6.3...v0.6.4) - 2026-11-14

### Fixes and performance

- *(ui)* Consolidate exclusive track play controls (#46)

## [0.6.3](https://github.com/jivanf/mousa/compare/v0.6.2...v0.6.3) - 2026-11-14

### Fixes and performance

- *(playback)* Allow repairing unavailable library tracks (#44)

## [0.6.2](https://github.com/jivanf/mousa/compare/v0.6.1...v0.6.2) - 2026-11-14

### Fixes and performance

- *(catalog)* Remove duplicate play focus outline (#39)

## [0.6.1](https://github.com/jivanf/mousa/compare/v0.6.0...v0.6.1) - 2026-11-13

### Fixes and performance

- *(playback)* Persist replacements to YouTube (#41)

## [0.6.0](https://github.com/jivanf/mousa/compare/v0.5.2...v0.6.0) - 2026-11-13

### Features

- *(mcp)* Add audio download tools (#37)

### Fixes and performance

- *(playback)* Repair known unavailable tracks (#38)

## [0.5.2](https://github.com/jivanf/mousa/compare/v0.5.1...v0.5.2) - 2026-11-13

### Fixes and performance

- *(playback)* Prefetch fallback before track transitions (#35)

## [0.5.1](https://github.com/jivanf/mousa/compare/v0.5.0...v0.5.1) - 2026-11-12

### Fixes and performance

- *(catalog)* Prevent play control thumbnail overlap (#33)

## [0.5.0](https://github.com/jivanf/mousa/compare/v0.4.0...v0.5.0) - 2026-11-08

### Features

- *(playlists)* Show track thumbnails in playlist rows (#32)

### Fixes and performance

- *(library)* Refine track playback controls (#30)

## [0.4.0](https://github.com/jivanf/mousa/compare/v0.3.1...v0.4.0) - 2026-11-07

### Features

- *(mcp)* Add local agent control server (#22)

### Fixes and performance

- *(catalog)* Use header space for collection controls (#28)
- *(storage)* Recover incompatible libraries with an update (#27)
- *(playback)* Preserve prepared streams across clock skew (#26)
- *(playback)* Replace unavailable YouTube uploads (#25)
- *(catalog)* Hide transient playback preparation control (#23)

## [0.3.1](https://github.com/jivanf/mousa/compare/v0.3.0...v0.3.1) - 2026-11-06

### Fixes and performance

- *(catalog)* Improve artwork rendering (#18)
- *(media-controls)* Encode transient track identifiers for MPRIS (#19)

## [0.3.0](https://github.com/jivanf/mousa/compare/v0.2.0...v0.3.0) - 2026-11-02

### Features

- *(ui)* Share collection layouts and add track search (#11)

### Fixes and performance

- *(ui)* Make input caret black (#15)
- *(windows)* Check for updates on every launch (#14)

## [0.2.0](https://github.com/jivanf/mousa/compare/v0.1.1...v0.2.0) - 2026-10-31

### Features

- *(catalog)* Add catalog browsing and playlist editing (#7)

### Fixes and performance

- *(playback)* Restore player interaction feedback (#8)

## [0.1.1](https://github.com/jivanf/mousa/compare/v0.1.0...v0.1.1) - 2026-10-27

### Fixes and performance

- keep queued audio gapless with native mpv playlist handoffs

## [0.1.0] - 2026-10-26

- First Windows and Linux release, including signed automatic background updates.

[0.1.0]: https://github.com/jivanf/mousa/releases/tag/v0.1.0
