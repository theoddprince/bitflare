<p align="center">
  <img alt="Bitflare icon" src="assets/brand/bitflare-icon-256.png" width="120">
</p>

<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/bitflare-wordmark-on-dark.png">
    <img alt="Bitflare — Disc Burning Suite" src="assets/brand/bitflare-wordmark-on-light.png" width="420">
  </picture>
</h1>

<p align="center">
  <img src="docs/screenshots/data-disc.png" alt="Bitflare's Data Disc page: a compilation of five folders and files with their type, size and location, a UDF 2.50 file system, and a capacity bar showing 16.38 GB of 23.31 GB used on a 25 GB Blu-ray" width="100%">
  <br>
  <sub>The Data Disc page: build a compilation, see how much of the disc it fills, then burn it or save it as an image.</sub>
</p>

<p align="center">
  <b>Burn data to Blu-ray and DVD, verified byte for byte. A free, open-source disc burning suite, written in pure Rust.</b><br>
  It talks to your drive directly, writes a UDF 2.50 file system without temporary files,<br>
  and reads every sector back to prove the disc is good. No licence key, no activation, no telemetry.
</p>

<p align="center">
  <img alt="100% Rust" src="https://img.shields.io/badge/100%25-Rust-b7410e?style=flat-square&logo=rust">
  <img alt="Windows · Linux · macOS" src="https://img.shields.io/badge/Windows%20%C2%B7%20Linux%20%C2%B7%20macOS-native-ff6a1a?style=flat-square">
  <img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-3a3a3a?style=flat-square">
  <img alt="Status: beta" src="https://img.shields.io/badge/status-beta-d69e2e?style=flat-square">
  <a href="https://github.com/theoddprince/bitflare/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/theoddprince/bitflare/actions/workflows/ci.yml/badge.svg"></a>
</p>

<br>

<p align="center">
  <a href="#features">Features</a> ·
  <a href="#supported-discs">Supported discs</a> ·
  <a href="#roadmap">Roadmap</a> ·
  <a href="#command-line">Command line</a> ·
  <a href="#get-started">Get started</a> ·
  <a href="#under-the-hood">Under the hood</a> ·
  <a href="#license-and-credits">License</a>
</p>

<br>

<table>
  <tr>
    <td width="25%" valign="top">
      <h3>🔥 Blu-ray, DVD and CD</h3>
      Burns BD-R, BD-RE, DVD±R, DVD±R DL, DVD±RW, DVD-RAM, CD-R and CD-RW, at the write speeds your drive reports for the disc that is actually inserted.
    </td>
    <td width="25%" valign="top">
      <h3>✅ Verified, byte for byte</h3>
      After writing, every sector is read back and compared with your files. "Verified" means the disc really holds what you burned.
    </td>
    <td width="25%" valign="top">
      <h3>⚡ Native and direct</h3>
      A Slint desktop app that sends MMC commands straight to the drive. No Electron, no web view, no IMAPI or cdrtools underneath.
    </td>
    <td width="25%" valign="top">
      <h3>🔒 Plays by the rules</h3>
      Bitflare never decrypts CSS, AACS or BD+. Commercially protected discs are detected and refused, with a clear message.
    </td>
  </tr>
</table>

## Features

### Data Disc

- **Build a compilation** with **Add Files** and **Add Folder**, or pass paths on the command line (`bitflare.exe "D:\Photos" "D:\Videos"`). Folders keep their full structure on the disc.
- **Capacity bar** against the inserted disc or a target size (CD, DVD, DVD DL, BD, BD DL). Sizes use the same units as Windows Explorer, so 25 GB Blu-ray shows as 23.31 GB, just like Explorer.
- **UDF 2.50**, the file system Blu-ray was designed for:
  - no 4 GB file-size limit;
  - long Unicode file names;
  - readable on Windows, macOS, Linux and Blu-ray players.
- **ISO 9660 + Joliet**, for CDs and the widest compatibility: Unicode names up to 64 characters, and files over 4 GB stored as several extents. Chosen automatically when a CD is inserted.
- **Multi-session:** leave **Finalize** off and add more files later. The new session keeps the files already on the disc, and newer files replace older ones with the same name.
- **Clear hints** under the capacity bar: ready to burn, doesn't fit, disc finalized, or no disc inserted.

### Burning

<p align="center">
  <img src="docs/screenshots/burn-dialog.png" alt="The Burn dialog: volume, contents, file system and target summary, a write-speed list of Maximum (6x), 6x, 4x and 2x read from the drive, and options to verify and finalize" width="62%">
</p>

- **Real write speeds.** The speed list comes from the drive itself (GET PERFORMANCE) for the disc in the tray. Bitflare recommends 4x for Blu-ray and 8x for DVD, a reliable middle ground.
- **Verify after burning** (on by default) reads back the whole disc and compares it with the source.
- **Finalize** closes the disc so it reads everywhere. Leave it off to keep the disc appendable.
- **Exclusive access:** while burning, the drive is locked so Explorer, AutoPlay and other programs can't interrupt the write.
- **Safety checks before writing anything:**
  - the disc must be blank (write-once media) or formatted (rewritable media);
  - the compilation must fit, counted to the exact sector;
  - the program must have write access to the drive.

### Progress and logs

<p>
  <img src="docs/screenshots/progress-writing.png" alt="The progress window while writing: phase, percentage, bytes written, speed and time left, with a live log" width="49%">
  <img src="docs/screenshots/progress-done.png" alt="The progress window after a successful job: a green progress bar and a success banner" width="49%">
</p>

- **Live progress:** phase (preparing, writing, flushing, finalizing, verifying), percentage, speed and time left.
- **A full log** of every step, with **Copy Log** to share it.
- **Clear results:** a success or error banner with the exact reason, such as the sector that failed verification.
- **Eject Disc** straight from the finished job.

### Disc images

- **Save as Image** writes the exact disc layout to an `.iso` file instead of a disc. You can mount it in Windows to check it before burning, or burn it later.
- **Burn an image** (`.iso`, or a BIN/CUE with data tracks; several tracks need a CD) on the **Disc Images** page, and see the files inside an ISO before burning it, with the same speed list, verify and finalize options as a data disc.
- **Create an image from a disc:** reads a data DVD, Blu-ray or single-track data CD sector by sector into an `.iso`, retrying weak sectors and naming the exact sector if one cannot be read.
- **SHA-256 checksums** of image files and of discs, so you can prove a copy is identical.
- **Streaming:** images and burns are produced on the fly from your files. A 50 GB compilation never needs 50 GB of temporary space.

### Audio CD

- **Add WAV, FLAC, MP3 and Ogg Vorbis files**; titles and artists come from their tags. Anything that is not 44.1 kHz is resampled with a high-quality FFT resampler; 44.1 kHz files go to disc sample for sample.
- **Reorder tracks**, choose 2-second gaps or **gapless**, and see the total time against an 80- or 74-minute CD.
- **Disc-at-once writing** with ISRC codes, as CD players expect. A **simulation** mode rehearses the whole burn with the laser off.
- **Audio and mixed-mode BIN/CUE images** burn the same way from the Disc Images page.

### Blu-ray Video

- **MKV episodes to a Blu-ray** that a standalone player (for example a Sony BDP-S1700) can play. H.264 video is kept as it is; AAC audio becomes PCM, AC3 audio and PGS subtitles are copied, and text subtitles become Blu-ray subtitles, in every language the files carry, with Arabic, Hindi and Thai shaped correctly.
- **HEVC, AV1, VP9 and 10-bit video are re-encoded** to Blu-ray H.264 with FFmpeg, on the graphics card when there is one (NVIDIA, Intel, AMD; otherwise the CPU), at a bitrate that fills the disc. DTS, E-AC3, Opus and FLAC audio become AC3, ASS subtitles become text. On Windows, Bitflare downloads a checksum-verified FFmpeg the first time it is needed.
- **Episode menu** with a button per episode, laid out to fit the screen however many episodes there are; each episode plays on into the next, and chapters every 5 minutes let you skip.
- **Pick the subtitle languages** and see the size against a BD-25 or BD-50 before you start. **Save Blu-ray Folder** to try it in VLC first, **Save to USB** to play the movie from a stick on your player, or **Burn Blu-ray** in one step.

### Rip Audio CD

- **Secure mode:** every block is read twice, with the drive's cache flushed in between, and must match, with no C2 errors reported. Blocks that don't match are read again until two reads agree. Sectors that never do are listed in the log as suspicious rather than passed off as good.
- **Read offset correction**, to the exact sample.
- **AccurateRip:** each track's checksum is compared with other people's rips of the same CD (optional; sends only the disc's ID).
- **Names** from the disc's CD-Text, or from MusicBrainz on request.
- **FLAC or WAV** with tags, plus a cue sheet and a log with the CRC32 and AccurateRip checksums of every track.

### Copy Disc

- **1:1 copies** of data DVDs, Blu-rays and CDs (sector for sector, then verified), and of audio and mixed-mode CDs (read securely with offset correction, written disc-at-once).
- **One drive or two:** the source is read into a temporary file first, so with one drive you just swap in a blank disc; with two, the copy goes straight to the second drive.
- Protected discs are refused, like everywhere else in Bitflare.

### Erase Disc

- **Quick or full erase** of CD-RW and DVD-RW.
- **Formatting** of DVD+RW, DVD-RAM and BD-RE. A BD-RE can keep its spare areas, so the drive can replace worn sectors, or skip them for the most capacity.
- Shows what will happen and roughly how long it takes, and asks for confirmation before anything is erased. Progress comes from the drive itself.

### Drive & Disc Info

<img src="docs/screenshots/drive-info.png" alt="Drive & Disc Info: the drive's model, firmware, the CD, DVD and Blu-ray media it reads and writes, audio extraction features, and the inserted blank BD-R with its free space and supported write speeds" width="100%">

- **The drive:** model and firmware, which CD, DVD and Blu-ray media it reads and writes, audio extraction and buffer-underrun protection.
- **The disc:** media type, state (blank, appendable, finalized), free space, supported write speeds and copy protection.
- **Tracks:** the track list with start, length and size.
- **Updates automatically** when a disc is inserted or removed.

## Supported discs

| Media | Burn | Notes |
|---|---|---|
| **BD-R** | ✅ | Tested on real hardware: 22.9 GB written, finalized and verified. |
| **BD-RE** | ✅ | Must be formatted (Erase Disc page). |
| **DVD+R / DVD+R DL** | ✅ | |
| **DVD+RW, DVD-RAM** | ✅ | |
| **DVD-R / DVD-R DL / DVD-RW** | ✅ | Incremental recording; not yet tested on real media. |
| **CD-R / CD-RW** | ✅ | Data (track-at-once) and audio (disc-at-once); not yet tested on real media. |
| **Commercial DVD-Video / Blu-ray** | 🚫 | Copy-protected discs (CSS, AACS, BD+) are detected and never copied. |

## Roadmap

Bitflare is in beta (0.12). Every module works and has automated tests against a simulated drive; burning BD-R and reading discs are proven on real hardware, and the remaining write paths (CD, DVD-R, audio CD, erase, copy) and the macOS backend need testing on real drives and media before 1.0.

| Module | Status |
|---|---|
| Data Disc (UDF 2.50) | ✅ Available |
| Burn to BD-R, BD-RE, DVD+R, DVD+RW with verify | ✅ Available |
| Save as Image (`.iso`) | ✅ Available |
| Drive & Disc Info | ✅ Available |
| Disc Images: burn ISO and single-track BIN/CUE, create ISO from disc, checksums | ✅ Available |
| Erase and format rewritable media | ✅ Available |
| CD and DVD-R burning, ISO 9660 / Joliet, multi-session | ✅ Available |
| Audio CD (WAV, FLAC, MP3, Ogg; audio BIN/CUE) | ✅ Available |
| Rip Audio CD (secure mode, AccurateRip, FLAC) | ✅ Available |
| Copy Disc (1:1 data discs, audio and mixed-mode CDs) | ✅ Available |
| macOS drive support (IOKit) | ✅ Available, untested on a Mac |
| Installers (MSI, `.dmg`, AppImage, `.deb`), remembered settings | ✅ Available |
| Blu-ray Video (MKV to BDMV, PGS subtitles, episode menu, HEVC re-encoding) | ✅ Available, played on a Sony BDP-S1700 |

The detailed plan, with a checklist per milestone, is in [docs/MILESTONES.md](docs/MILESTONES.md).

## Command line

```sh
bitflare                                   # open the app
bitflare "D:\Photos" "D:\Videos\trip.mp4"  # open the app with these items in the compilation
```

`bitflare-cli` is a console tool for diagnostics and scripting:

```sh
bitflare-cli drives                                  # list optical drives
bitflare-cli info F:                                 # drive features, disc, speeds, burn readiness
bitflare-cli make-image --label "Backup" out.iso D:\Docs D:\Photos   # build a UDF 2.50 image
bitflare-cli make-image --fs iso out.iso D:\Docs                # ...or ISO 9660 + Joliet
bitflare-cli ls-image out.iso                                   # list the files in an ISO image
bitflare-cli burn --fs iso --no-finalize D:\Docs               # burn files; leave the disc open for more
bitflare-cli burn-image --speed 4 backup.iso                    # burn an .iso or data .cue, then verify
bitflare-cli read-image disc.iso                                # save a data disc as an .iso
bitflare-cli checksum disc.iso                                  # SHA-256 of an image file...
bitflare-cli checksum F:                                        # ...or of the disc in a drive
bitflare-cli erase --full F:                                    # show what a full erase would do...
bitflare-cli erase --full --yes F:                              # ...and do it
bitflare-cli format --no-spare --yes F:                         # format a BD-RE for maximum capacity
bitflare-cli burn-audio --gap 0 *.flac                         # gapless audio CD
bitflare-cli burn-audio --simulate a.mp3 b.wav                  # rehearse with the laser off
bitflare-cli audio-info song.mp3                                # length and tags
bitflare-cli cd-info F:                                         # tracks, CD-Text, AccurateRip / MusicBrainz IDs
bitflare-cli rip --offset 6 --musicbrainz --accuraterip --out D:\Music F:
bitflare-cli make-bluray --out D:\Show *.mkv                 # MKV episodes to a Blu-ray folder
bitflare-cli make-bluray --subs eng,ger --burn F: *.mkv         # ...or burn it, with two subtitle languages
bitflare-cli rebuild-menu --title "My Show" D:\Show             # redraw the menu, keep the episodes
bitflare-cli copy --from F: --to G:                             # copy between two drives
bitflare-cli copy --from F:                                     # one drive: swap discs when asked
bitflare-cli eject F:
bitflare-cli lock-test F:                            # check exclusive drive access (writes nothing)
```

Drives can be given as `F:`, `F` or `\\.\F:` on Windows, and as `sr0` or `/dev/sr0` on Linux.

## Get started

### Install

Each [release](https://github.com/theoddprince/bitflare/releases) has installers:

| OS | Download |
|---|---|
| **Windows 10/11** | `Bitflare-<version>-windows-x64.msi`: a setup wizard (license, install folder, optional desktop shortcut). Remove it with **Uninstall Bitflare** in the Start menu, in Windows Settings, or in Bitflare's **About** dialog (click the Bitflare name at the bottom of the sidebar). |
| **macOS 11+** (Apple Silicon and Intel) | `Bitflare-<version>-macos-universal.dmg`. The app is not notarized: the first time, right-click it and choose **Open**. |
| **Linux** | `Bitflare-<version>-linux-amd64.deb`, or the portable `Bitflare-<version>-linux-x86_64.AppImage` |

Bitflare remembers your last drive and choices (file system, verify, rip settings) between runs.

### Build from source

You need a stable Rust toolchain, 1.88 or newer, from [rustup.rs](https://rustup.rs).

```sh
git clone https://github.com/theoddprince/bitflare
cd bitflare
cargo build --release
./target/release/bitflare          # Windows: target\release\bitflare.exe
```

| OS | Notes |
|---|---|
| **Windows 10/11** | Builds as-is with the MSVC toolchain. Burning normally works without administrator rights; if a drive refuses access, start Bitflare with **Run as administrator**. |
| **Linux** | The drive engine (SG_IO on `/dev/sr*`) builds and is tested in CI. Add your user to the `cdrom` (or `optical`) group for drive access. The desktop app needs the usual Slint dependencies (`libfontconfig1-dev`, `libxkbcommon-dev`). |
| **macOS** | Drives are driven through IOKit (`SCSITaskDeviceInterface`). macOS only allows this with exclusive access, so Bitflare unmounts the inserted disc while it uses the drive and mounts it again afterwards; press refresh after changing discs. The macOS backend has not been tested on a Mac yet. |

Tips for a good burn:

- Use good media (Verbatim or Panasonic BD-R) and **4x** on Blu-ray rather than the maximum speed.
- Keep **Verify** on. It roughly doubles the time, and it is the only way to know the disc is readable.
- Keep the computer awake and plugged in until the job finishes.

## Under the hood

```text
crates/bc-scsi    raw MMC/SCSI access: CDB builders, sense decoding, the DriveTransport trait,
                  backends for Windows (SPTI), Linux (SG_IO) and macOS (IOKit), and a mock transport
crates/bc-drive   typed drive queries: inquiry, media profiles, disc and track information,
                  TOC, capabilities, write speeds, copy-protection flags
crates/bc-fs      the UDF 2.50 and ISO 9660 + Joliet builders, an ISO 9660 reader, cue sheets,
                  checksums, and the streamed image they produce
crates/bc-audio   audio decoding (symphonia), resampling (rubato), FLAC (flacenc) and WAV writing
crates/bc-meta    AccurateRip and MusicBrainz: disc IDs, checksums, lookups
crates/bc-burn    the write engine: target checks, write modes (sequential, track-at-once,
                  incremental, overwrite), multi-session, verification; disc reading; erasing
crates/bc-gui     the Bitflare desktop app (Slint): theme, custom widgets, icons, jobs
crates/bc-cli     the bitflare-cli diagnostic tool
```

- **No middleman.** Bitflare sends MMC commands to the drive itself, so it controls write speed, closing and finalizing, and can report exactly which command and sector failed.
- **Checked against the real world.** UDF images are verified by mounting them with Windows' own UDF driver and comparing every file's hash. That includes Unicode names, empty files, and files larger than 1 GB that span several extents.
- **Tested without a drive.** The burn sequence (write, flush, close, finalize) runs against a mock drive in the test suite.
- **CI** lints and tests the engine on Windows, Linux and macOS, and builds the desktop app on Windows, for every push.

## License and credits

The code is dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

- The Bitflare logo and wordmark in [`assets/brand`](assets/brand) belong to the project owner; please use them only to refer to Bitflare.
- Icons are based on [Lucide](https://lucide.dev), used under the ISC License (see [`LICENSE-LUCIDE`](crates/bc-gui/ui/icons/LICENSE-LUCIDE)).
- The screenshots use made-up demo data.
