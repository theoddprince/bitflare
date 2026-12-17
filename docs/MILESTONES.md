# Bitflare milestones

What is left to build before Bitflare is complete, in the order it will be built. Each
milestone builds on the ones before it. A milestone is done when every box is ticked,
`cargo clippy` and `cargo test` pass on all three platforms, and the README is updated.

Status: ✅ done · 🚧 in progress · ⏳ not started

| # | Milestone | Version | Status |
|---|---|---|---|
| 1 | [Disc Images](#m1-disc-images) | 0.2.0 | ✅ |
| 2 | [Erase and Format](#m2-erase-and-format) | 0.3.0 | ✅ |
| 3 | [CD and DVD-R burning, ISO 9660 / Joliet](#m3-cd-and-dvd-r-burning-iso-9660--joliet) | 0.4.0 | ✅ |
| 4 | [Audio CD](#m4-audio-cd) | 0.5.0 | ✅ |
| 5 | [Rip Audio CD](#m5-rip-audio-cd) | 0.6.0 | ✅ |
| 6 | [Copy Disc](#m6-copy-disc) | 0.7.0 | ✅ |
| 7 | [macOS drive support](#m7-macos-drive-support) | 0.8.0 | ✅ (untested on a Mac) |
| 8 | [Installers and 1.0](#m8-installers-and-10) | 0.9.0 | ✅ (1.0 after hardware testing) |
| 9 | [Blu-ray Video](#m9-blu-ray-video) | 0.10.0, 0.11.0, 0.11.1, 0.12.0, 0.12.1, 0.12.2, 0.12.3 | ✅ |

---

## M1: Disc Images

Burn existing image files and turn data discs into image files. Replaces the
"Disc Images" placeholder page.

- [x] Engine: burn an `.iso` file to every supported target (BD-R, BD-RE, DVD+R, DVD+RW), streamed from the file, with verify.
- [x] Engine: read a data disc (DVD, Blu-ray, data CD) to an `.iso` file, with retries on read errors, progress and cancel.
- [x] Copy-protected discs are refused before reading: CSS/CPRM/AACS DVDs by their copyright structure, pressed BD-ROMs as AACS, and any sector the drive reports as protected (ASC 6Fh).
- [x] Cue sheet parser; a BIN/CUE with a single data track (MODE1/2048 or MODE1/2352) can be burned or converted to ISO.
- [x] SHA-256 checksum of an image file and of a disc.
- [x] CLI: `burn-image`, `read-image`, `checksum`.
- [x] GUI: Disc Images page with "Burn image" and "Create image from disc", using the existing burn dialog and progress window.
- [x] Tests: image source sizing and padding, cue parsing, disc reading against the mock drive.

Hardware check still to do: burn an `.iso` to a real BD-R and read a real unprotected data disc
back. Image burning uses the same write path as data discs, which is already proven on BD-R.
On a real drive, a pressed BD-ROM was refused as expected.

Moved out: burning BIN/CUE with audio or several tracks needs raw CD writing (M3/M4).
Browsing image contents needs an ISO 9660 reader (M3).

## M2: Erase and Format

Make rewritable media reusable. Replaces the "Erase Disc" placeholder page.

- [x] CDBs: BLANK (A1h), FORMAT UNIT (04h), READ FORMAT CAPACITIES (23h), REQUEST SENSE (03h).
- [x] Quick and full erase for CD-RW and DVD-RW.
- [x] Format and quick-reformat for DVD+RW, DVD-RAM and BD-RE (with and without spare areas, quick or with full certification on BD-RE).
- [x] Progress from the drive's sense-key progress indicator.
- [x] An unformatted BD-RE / DVD+RW is no longer a dead end: the burn hint and error point to the Erase Disc page and `bitflare-cli format`.
- [x] CLI: `erase`, `format`. Both print the plan and change nothing unless `--yes` is given.
- [x] GUI: Erase Disc page showing media type and state, with a confirmation step.

Hardware check still to do: erase a CD-RW / DVD-RW and format a BD-RE and DVD+RW on a real
drive. The format type and subtype choices follow MMC-6 and are covered by mock tests only.

## M3: CD and DVD-R burning, ISO 9660 / Joliet

Burn data to every common recordable disc type.

- [x] MODE SELECT(10) and the write parameters page (05h).
- [x] CD-R / CD-RW data burning, track-at-once.
- [x] DVD-R / DVD-RW (sequential) and DVD-R DL, incremental recording. Restricted-overwrite DVD-RW and DVD-RAM are written in place.
- [x] ISO 9660 + Joliet file system builder (for CDs and maximum compatibility), selectable on the Data Disc page. Files over 4 GiB use several extents.
- [x] ISO 9660 / Joliet reader, used to browse image contents on the Disc Images page (`bitflare-cli ls-image`).
- [x] Burn BIN/CUE images with several MODE1 data tracks (to CD).
- [x] Multi-session: append a new ISO 9660 session to an open disc, keeping the previous session's files.

Moved to M4: session-at-once / disc-at-once writing (SEND CUE SHEET), which audio CDs need
anyway. Not done: browsing UDF-only images (needs a UDF reader); DVD-R disc-at-once.

Verified: ISO images mounted with Windows' own CDFS driver match their sources byte for byte,
including Unicode names, a name shortened to the 64-character Joliet limit, an empty file and
a 4.5 GB file stored in two extents. Still to do on hardware: burn a CD-R, a DVD-R and a
second session onto an open disc.

## M4: Audio CD

Replaces the "Audio CD" placeholder page.

- [x] Decode WAV, FLAC, MP3 and OGG; resample to 44.1 kHz / 16-bit stereo (new `bc-audio` crate).
- [x] Disc-at-once raw writing (SEND CUE SHEET, 2352-byte sectors), pauses between tracks, gapless.
- [x] ISRC codes in the cue sheet. Simulation (test write) mode.
- [ ] CD-Text. Writing it means sending R-W subchannel packs in the lead-in, which differs
      between drives and cannot be checked without hardware; postponed until it can be tested.
- [x] Track list with reordering and total time against 74 / 80 minutes.
- [x] Burn audio and mixed-mode BIN/CUE images (AUDIO and MODE1 tracks).

Verified: decoding of real files (a 48 kHz MP3 with tags, a 22 kHz WAV), passthrough is
sample-exact, resampled output has the exact expected length. Cue sheet bytes are unit
tested. Still to do on hardware: a simulated and a real audio CD burn. Pregap audio stored in
a BIN (between INDEX 00 and 01) is replaced by silence.

## M5: Rip Audio CD

Replaces the "Rip Audio CD" placeholder page.

- [x] READ CD with C2 error pointers; secure mode with repeated reads, cache flushing between
      reads, and per-sector majority voting; unstable sectors are reported, not hidden.
- [x] Drive read-offset correction (sample exact, silence outside the disc); AccurateRip v1/v2
      checksums and database lookup (new `bc-meta` crate).
- [x] Track names from CD-Text and MusicBrainz.
- [x] Output to FLAC or WAV with tags, plus a cue sheet and a rip log (CRC32, AccurateRip).

Not done: automatic read-offset detection (the user enters the drive's offset from the
AccurateRip list); pregaps and hidden tracks are not preserved in the cue sheet.

Verified offline: the MusicBrainz disc ID matches the example in MusicBrainz's documentation;
FLAC output decodes back sample-exact with its tags; offset and secure-mode logic are tested
against a mock drive whose samples encode their own position. The online lookups have not
been run against the live services, and no real CD has been ripped yet.

## M6: Copy Disc

Replaces the "Copy Disc" placeholder page.

- [x] Copy through a temporary image: with one drive (swap discs) or two (written straight
      to the second drive in the same job).
- [x] Audio and mixed-mode CD copy: audio read securely with offset correction, data tracks
      sector by sector, written disc-at-once with the same track order and lengths.
- [x] Sector-exact DVD, Blu-ray and data CD copy.
- [x] Verification of data copies; protected discs refused (same check as M1).

Not done: raw copies with subchannel data, so CD-Extra (multi-session), index-0 pregap
positions, ISRC and CD-Text are not carried over (multi-session CDs are refused); the layer
break of dual-layer discs is chosen by the drive, which matters only for DVD-Video.
Untested on hardware.

## M7: macOS drive support

- [x] IOKit backend (`SCSITaskDeviceInterface`) for enumerate, open and execute, with exclusive
      access; the disc is unmounted with `diskutil` when needed and mounted again on close.
- [x] CI runs the drive engine tests on macOS against the mock transport and builds the app.

Interface IDs and vtable layouts are copied from Apple's published `SCSITaskLib.h`. The code
type-checks for `aarch64-apple-darwin` and `x86_64-apple-darwin`, but has never run on a Mac:
the first test there should be `bitflare-cli drives` and `bitflare-cli info`. The disc-change
poller is off on macOS, since each drive access unmounts the disc.

## M8: Installers and 1.0

- [x] Windows MSI (WiX v5, `packaging/windows/bitflare.wxs`). Not code-signed: there is no certificate.
- [x] macOS universal `.dmg` (ad-hoc signed, not notarized), Linux AppImage and `.deb`.
- [x] Release workflow (`.github/workflows/release.yml`): on a `v*` tag matching the workspace
      version, builds every installer and attaches them, with SHA-256 sums, to a draft release.
- [x] Settings persisted between runs (last drive, file system, verify/finalize, audio and rip
      options), as JSON in the per-user config folder.
- [x] README updated; status changed from alpha to beta.

Version 0.9.0 rather than 1.0.0: most write paths have only run against the simulated drive.
The release workflow has not run yet (it needs a tag), so the installers are unbuilt so far.

## M9: Blu-ray Video

Turns MKV episodes into a BDMV Blu-ray that a standalone player can play, natively in Rust
(crate `bc-video`, no ffmpeg or tsMuxeR).

- [x] MKV demuxer (lacing, zlib and header-stripping compression).
- [x] H.264 remuxed without re-encoding: Annex B, an AUD per access unit, SPS/PPS before each IDR.
- [x] AAC decoded to 48 kHz LPCM (Blu-ray does not allow AAC).
- [x] M2TS muxer (192-byte packets, 27 MHz arrival times, PAT/PMT/PCR, aligned units).
- [x] `index.bdmv`, `MovieObject.bdmv`, MPLS playlists with chapters every 5 minutes, CLPI
      with EP maps, `BACKUP` copies; one title per episode, each playing on into the next.
- [x] Text subtitles (`S_TEXT/UTF8`) rendered to PGS, one stream per language: shaping with
      rustybuzz, right-to-left text, embedded Noto fonts (Latin, Arabic, Devanagari, Thai).
- [x] Episode menu: an H.264 still background and an Interactive Graphics page with a button
      per episode; First Play and Top Menu open it.
- [x] GUI page **Blu-ray Video** (episodes, title, languages, size against BD-25/BD-50, Save
      Blu-ray Folder, Burn Blu-ray) and `bitflare-cli make-bluray`.

Checked in VLC 3 (libbluray): the menu, navigation, all 14 titles, seeking, chapters, and
the subtitles in every language. A 14-episode, 15.6-hour series with 14 subtitle languages
authors in about 2 minutes to 24.9 GB, inside a BD-25.

0.11.0 adds re-encoding through FFmpeg for sources Blu-ray does not allow (HEVC, AV1, VP9,
10-bit or level > 4.1 H.264, non-Blu-ray resolutions): H.264 High@4.1, 1-second GOPs, on
NVENC / Quick Sync / AMF or x264, sized to fill the disc. AC3 audio and PGS subtitles are
passed through; DTS, E-AC3, Opus and FLAC become AC3; ASS becomes plain text. Not done:
VobSub subtitles, ASS styling, HDR-to-SDR tone mapping. Source GOPs longer than the 1 second the Blu-ray spec allows are passed through
unchanged; most players accept that, but only a real player can confirm it.

0.11.1: a 25-episode disc burned from HEVC sources plays on a Sony BDP-S1700. The menu now
picks its column count and button size so every button stays inside the TV-safe area for
any number of episodes (before, more than 24 ran off the bottom of the screen);
`bitflare-cli rebuild-menu` redraws the menu of an existing Blu-ray folder.

0.12.0: a single 4K HEVC movie burned without the episode menu was refused by the Sony
("cannot read the disc") while the same movie with the menu played. Discs without a menu
pointed First Play and Top Menu straight at the movie's own title; they now start from a
separate entry object that jumps to title 1 (a burn confirming the fix on the Sony is still
to come). **Save to USB** keeps only the playable `.m2ts` files, named after the title, on a
USB stick, which the Sony plays; FAT32 sticks are refused before any conversion.

0.12.1: the progress bar stayed at 0% while a 4K HEVC movie was re-encoded, because FFmpeg 8
reports no output time when subtitle streams are copied; progress now counts frames instead.
NVENC was never chosen on an RTX 4070 Ti SUPER (driver 616.92), which rejects `-refs` next to
`-level`; without `-refs` the encode still meets level 4.1 with 4 reference frames.

0.12.2: with NVENC, a 4K source is now decoded, scaled to 1080p and converted to 8-bit on the
NVIDIA card (`scale_cuda`, `pad_cuda`), about twice as fast as scaling on the CPU (175 against
82 fps on a 4K HEVC 10-bit movie); sources NVDEC cannot decode, such as 10-bit H.264, are
redone with CPU scaling. The progress window no longer shows authoring progress as megabytes:
it shows percent, time elapsed and time left.

0.12.3: a BD-R burn failed at 83% because the drive (a slim BU40N at 4x) left one WRITE
unanswered for over 60 s and Windows aborted it ("semaphore timeout", error 121). A WRITE may
now take 5 minutes, and the error explains it is the drive or the disc and what to try. A
failed or cancelled Blu-ray burn no longer throws the converted video away: it is kept, the
progress window offers Burn Again, and the next burn of the same episodes and options skips
converting. It is deleted after a successful burn, when the episodes are cleared, and when
Bitflare closes.

## Before 1.0: hardware test checklist

- [ ] Burn an `.iso` to BD-R and DVD+R; read an unprotected data disc to `.iso` (M1).
- [ ] Erase a CD-RW and DVD-RW; format a BD-RE and DVD+RW (M2).
- [ ] Burn a CD-R and a DVD-R; add a second session to an open disc (M3).
- [ ] Simulate, then burn, an audio CD; burn an audio BIN/CUE (M4).
- [ ] Rip an audio CD with AccurateRip on; check the matches (M5).
- [ ] Copy a data DVD and an audio CD with one drive (M6).
- [ ] On a Mac: `bitflare-cli drives`, `info`, then a burn (M7).
- [ ] Install each package from a release build (M8).
- [ ] Burn a Blu-ray Video to a BD-RE and play it on a standalone player: menu, every
      episode, subtitles, audio, chapter skip; then on a BD-R (M9).
