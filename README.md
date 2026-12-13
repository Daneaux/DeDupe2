# DeDupe2

DeDupe2 finds duplicate photos and videos across your libraries and drives,
moves the extra copies out of the way, and organizes what's left into dated
folders. It runs as a small local web app: you point it at folders, review
what it found, and decide what happens to each file.

**It never deletes anything.** Files it removes from a library go to a
*purgatory* folder you choose, keeping their original folder layout, so you
can inspect them and empty purgatory yourself when you're satisfied.

## Running it

You need a recent Rust toolchain ([rustup.rs](https://rustup.rs)).
[`exiftool`](https://exiftool.org) is optional. If it's installed, DeDupe2
uses it as a last resort for capture dates in formats the built-in readers
can't handle.

```bash
cargo run --release --bin webService
```

Then open <http://127.0.0.1:3000>. To use another port:

```bash
cargo run --release --bin webService -- --port 8080
```

The server only listens on `127.0.0.1` and refuses requests that come from
other websites, so neither another machine nor a page open in your browser
can drive it.

## What each tab does

| Tab | Purpose |
|---|---|
| **Compare Folders** | Compare a library (A) against a candidate tree (B): files only in A, only in B, and in both. Run **Deep scan** to prove the matches, move proven duplicates to purgatory, and copy or move B's originals into A by capture date. |
| **Compare Sets** | Compare one tree against several candidate trees at once: what each candidate adds and what is shared. |
| **Consolidate** | Within one year folder, merge same-date event folders (`07-30` and `07-30 Hawaii`) into one and move proven duplicates to purgatory. |
| **Organize** | Move or copy a tree into a destination laid out by capture date, using a template such as `YYYY/MM-DD <folder description>`. Files that already exist at the destination are left where they are. |
| **Verify** | Check that every file sits in the folder its capture date implies, and re-home the ones that don't. |
| **Similar** | Find visually similar images (resized, recompressed, edited) by perceptual hash, within one tree or between two, and decide per row which copy to keep. |
| **Settings** | See where the hash database lives and what it holds; move it, tidy it, or clear it. |

## How duplicates are decided

Throwing away an original by mistake is the worst thing this app could do,
so a file is moved to purgatory *as a duplicate* only when its full content
is proven identical to a copy that stays:

1. A hash of the first 64 KB of each file's image data (metadata stripped)
   nominates candidates.
2. Each candidate pair is then proven by full content (the deep scan):
   identical bytes, or identical complete image data, so a copy whose only
   difference is edited EXIF still counts. Pictures that only decode to the
   same pixels from different encodings are *not* proven, and stay.
3. Right before moving, the proof is checked again from the database,
   without re-reading either file: both full results must be stored and
   still prove the same picture, and both files must still have the size
   and modification time they had when proven. A keeper that has gone, a
   file that changed since the scan, the same file reached by two paths
   (hard link, case variant), and anything never fully read all mean the
   file stays where it is.

Files that can't be read or decoded are never treated as duplicates of each
other. When identical copies differ only in metadata, the one with an
embedded capture date wins, then the larger file, then the shorter name.

The **Similar** tab is the exception by design: similar images are *not*
identical, and you choose which to keep.

A move within one volume is a rename (no bytes copied); across volumes it
is copy, then verify against the stored BLAKE3 digest, then remove the
source. A failure at any step leaves the source untouched, and existing
files are never overwritten: name collisions get a ` (1)` suffix.

Every move, copy, purge and delete is logged in the database before it
touches the disk and marked done (or failed) after. If the app stops in
between, the next start settles the move from what is on disk; when both
copies exist and differ, both are kept and the move is reported.

## Supported formats

- **Stills:** JPEG, PNG, HEIC/HEIF, AVIF, TIFF, DNG
- **RAW:** CR2, CR3, CRW, NEF, NRW, ARW, SR2, SRF, RAF, RW2, RWL, ORF, PEF,
  SRW, X3F, 3FR, IIQ, ERF, FFF, KDC, DCR, DCS, MEF, MOS, MRW, BAY, ARI, RAW
- **Video:** MOV, MP4, M4V, MTS, M2TS, AVI

## Capture dates

Dates come from the file itself: EXIF, Canon CIFF, RAW metadata, XMP, movie
track headers, and `exiftool` when it's installed. If a file has no date of
its own, the nearest dated folder within three levels above it stands in.
Recognised folder names include `2013/07-30 Hawaii`, `Hawaii 2013-07-30`,
`2013_07_30`, `2013.07.30`, `20130730`, `30-07-2013`, `30 July 2013`,
`July 30, 2013`, and the month-only `2013-07` and `July 2013`.

Ambiguous names such as `07-08-2013` (7 August or 8 July?) are left undated
rather than guessed. Month-only dates go into a folder without a day: with
`YYYY/MM-DD <folder description>`, `July 2013 trip` becomes `2013/07 trip`.

## The hash database

Every file is hashed at most once: the 64 KB hash, the full-content
digests, the capture date and the perceptual fingerprints are stored in a
SQLite database as soon as they are known, and reused by every tab and every
later run until the file's size or modification time changes. Files are
keyed by volume and path within it, so an external drive keeps its results
wherever it's mounted. The database also holds the log of every move.

The database lives at the path in the settings file, else
`$DEDUPE2_CACHE`, else the default below. On start the old scan cache
(`scan-cache.bin`, next to the default database) is imported once; it is
never modified or deleted. If the database can't be opened, it is left
alone and the app runs with an in-memory database.

| Variable | Default (macOS / Linux) |
|---|---|
| `DEDUPE2_CACHE` | `~/Library/Caches/dedupe2/hashes.sqlite` / `~/.cache/dedupe2/hashes.sqlite` |
| `DEDUPE2_SETTINGS` | `~/Library/Application Support/dedupe2/settings.json` / `~/.config/dedupe2/settings.json` |
| `DEDUPE2_PORT` | `3000` (`--port` takes precedence) |

## Development

```bash
cargo test
```

```bash
cargo clippy --all-targets
```

Tests use the sample files in `tests/TestImages`. Layout:

- `src/hashing/`: the hashing service, the only code that reads files to identify them: file identity, extraction, the SQLite store, the move journal, and the old-cache import
- `src/scanner/`: discovery, comparison and similarity, all through the hashing service
- `src/filemover/`: the move workflows; every move goes through the journal (`hashing::moves`), and `safe_fs.rs` is the only code that copies, renames or removes files
- `src/exif/`: capture-date extraction
- `src/image_reader/`: format detection, decoding, perceptual hashes, thumbnails (its old image-data hash functions are compiled for tests only, as the oracle the extractors must match)
- `src/web/`: the axum app; one module per tab in `pages/`

One commit only reformats the code. To keep it out of `git blame`:

```bash
git config blame.ignoreRevsFile .git-blame-ignore-revs
```
