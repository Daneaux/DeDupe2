# DeDupe2

DeDupe2 finds duplicate photos and videos across your libraries and drives,
moves the extra copies out of the way, and organizes what's left into dated
folders. It runs as a small local web app: you point it at folders, review
what it found, and decide what happens to each file.

Automatic duplicate cleanup sends extra copies to a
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
| **Merge Backups** | Preview and move missing files from multiple unchanged backups into one authority folder by filename and size. |
| **Consolidate** | For each same-day group, click an existing folder name or type a new label after the fixed date. All scanned media is gathered into one folder per date, with confirmed extra copies moved to purgatory. |
| **Organize** | Move or copy a tree into a destination laid out by capture date, using a template such as `YYYY/MM-DD <folder description>`. Files that already exist at the destination are left where they are. |
| **Verify** | Check that every file sits in the folder its capture date implies, and re-home the ones that don't. |
| **Similar** | Find visually similar images (resized, recompressed, edited) by perceptual hash, within one tree or between two, and review suggested moves into home and purgatory. |
| **Volumes** | Inspect mounted and offline drives, refresh or clear individual caches, and back up or restore the local database. |
| **Settings** | See where the hash database lives and what it holds; move it, tidy it, or clear it. |

## Similar scan progress

**Find similar** lists each tree once. Its progress rows stay visible above
the results. Listing counts all supported media. The next row counts lossy
images checked for visual and shallow hashes, including cache hits.
Only potential exact matches need full verification. The visual comparison
then uses the remaining fingerprints in memory. A row showing **No files**
means that stage had no work.

### Review Similar moves

Choose home (A) and optionally a source (B). Check pairs to include them in
review. Selecting all applies to filtered rows on every page of that table.
Narrowing the filter drops hidden selections. Exact copies have their own
selection. Choose one purgatory folder outside the scanned trees.

Larger files rank first, then more pixels, with A winning a tie. Compare the
previews because similar pictures can be different and size alone cannot
guarantee quality. When several checked pairs share an A file, only the
highest-ranked version stays at home. An incoming B lands in the matched
A folder before the old A moves out. Other selected copies keep their
relative paths under `A/` or `B/` in purgatory.

**Review selected moves** shows the actual paths, including collision suffixes.
Only confirming starts the moves. A changed plan requires another review.
On failure the batch stops and reports completed moves without rolling them back.

## Deep scans of large comparisons

**Compare Folders** keeps the last three comparisons with potential matches in
server memory. **Deep scan** sends a comparison ID and checks the files in
each group. A candidate matching several destination copies counts once in
the confirmed file list. The results show up to 500 example false positives.
Only verified differences join the originals list. Read failures stay unresolved. After a server restart
or if a comparison has expired, run **Compare** again.

## Merging unchanged backups

In **Merge Backups**, enter an existing authority folder and one source
folder per line. Choose separate trees, then select **Preview moves**.
The preview compares exact, case-sensitive filenames (including extensions)
and byte sizes anywhere in each tree. It skips symlinks, `.dedupe2` and
`.DS_Store`. Two different files with the same name and size count as a
match. Use this only when the backups have stayed unchanged.

Each root has its own progress bar, current directory, and running counts.
Percentages estimate how much of the tree has been visited. The scan
checks that prospective source files open without reading their contents.
Unreadable files and subfolders appear under **Skipped** with the reason.
A skipped authority subfolder can hide matches. Check the list before moving.
The authority root itself must be readable.

The first source listed takes priority. Matching files stay where they are.
Click a folder name in the **Source** column to keep that folder and everything
below it. For example, clicking `Trip` in `/Disk/Backup/Photos/Trip/Day1/a.jpg`
sends it to `Trip/Day1/a.jpg` under the authority. This applies to every file
in that branch. Clicking `Disk` keeps the entire path starting at `Disk` for
this source only. **Reset folder choices** restores the source-relative layout.

Review the proposed destinations before moving. The app uses numbered
`Backup conflicts` folders for occupied paths. It rechecks the plan before
moving. The comparison itself reads no file contents.

**Verify cross-drive copies with BLAKE3 hashes** is on by default. Uncheck it
to skip hashing during backup moves. The app still flushes the copy to disk,
checks its size and rechecks the source metadata before removing the source.
This faster check cannot detect corruption that preserves file size. Moves
on the same volume normally use a rename with either setting.

### Removing a source folder

In the Merge Backups preview, click **Delete folder…** on a file. The dialog
starts at its containing folder. You can also select an ancestor up to the
source root. Check the full path and item count before confirming. This
removes the folder and **everything in it**, including hidden files, nested
folders, and duplicates omitted from the table.

**Move to Trash** uses macOS Trash. If unavailable, the app reports an error.
**Delete permanently** bypasses Trash and cannot be undone. These explicit
folder operations bypass purgatory and the individual file move journal.
After removal the app updates the cache and compares the remaining sources
again, so another copy of a missing file may appear.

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

Compare Folders keeps unreadable or undecodable files out of Originals
even when their folder provides a date. A cached raw prefix for such a file
does not qualify as an image match. The next scan retries older TIFF decode
failures automatically, including files with 16-bit strip offsets or lengths.

When identical copies differ only in metadata, the one with an
embedded capture date wins, then the larger file, then the shorter name.

The **Similar** tab is the exception by design: similar images are *not*
identical, so review each suggestion before confirming.

A move within one volume normally uses a rename. Across volumes the app
copies the file and verifies it before removing the source. Only Merge
Backups offers the size-only option described above. A failure at any step leaves the source untouched, and existing
files are never overwritten: name collisions get a ` (1)` suffix.

Individual file moves, copies, purges and deletes are logged before the app
touches the disk and marked done (or failed) after. If the app stops in
between, the next start settles the move from what is on disk; when both
copies exist and differ, both are kept and the move is reported.

## Supported formats

- **Stills:** JPEG, PNG, HEIC/HEIF, AVIF, TIFF, DNG
- **Photoshop:** PSD and PSB. The scan hashes the document header, color data,
  resources other than EXIF/XMP, layers, masks and composite channels.
  Matching previews alone cannot prove equality. Thumbnail previews support
  raw and PackBits/RLE 8-bit RGB and grayscale composites up to 32 megapixels.
  Other encodings can still be compared. Similar keeps its existing lossy
  image filter. Run a regular scan to discover previously skipped documents.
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

The 64 KB hash, the full-content
digests, the capture date and the perceptual fingerprints are stored in a
SQLite database as soon as they are known, and reused by every tab and every
later run until the file's size or modification time changes or you request a refresh. Files are
keyed by volume and path within it, so an external drive keeps its results
wherever it's mounted. The database also holds the log of every move.

**Decode failures and read errors** under each volume groups present files
by extension and lists their paths and failure stages. Expand a format on
a mounted drive to inspect headers. QuickTime reference movies without
embedded media stay unresolved. DeDupe2 never follows their external aliases.
A file with an invalid trailer can pass the shallow check and fail the full
check. Missing files, purgatory, unchecked files and legacy entries without
a recorded extraction attempt are excluded.

**Retry failures** checks only failed paths under the selected scan folder,
honors the library and app exclusions, and repeats the full read for files
with deep records. It updates the cache without editing the files. The
JPEG reader recognizes the specific “Service Unavailable” prefix followed
by a JPEG stream. Retrying does not remove the prefix from disk.

**Volumes** shows the active database path and the shared filename for each
drive. Older offline drives may lack a name or last-seen time until reconnected.
To refresh a mounted volume, leave its root selected or enter a subfolder.
**Refresh scan** updates counts after deletions and reuses unchanged hashes.
It checks files as it walks the folder. The bar tracks previously cached
paths, including checks for missing files at the end. New files count toward
the running file total. The first scan has no previous total to use for a percentage.
It shallow-scans new and changed files. The same checkbox on media scans
checks for missing files within the scanned folders. Only confirmed missing
paths leave the live counts. A read error alone never removes a file.

Select **Ignore iPhoto and Photos libraries** to skip `iPhoto Library`,
`.photolibrary`, `.migratedphotolibrary`, `.iphotolibrary` and `.photoslibrary` folders, or **Ignore
Mac apps** to skip `.app` bundles. The choices are independent. Skipped folders
retain their previous cache entries. Merge Backups always reads the current
directory listing and also supports both exclusions.

**Refresh shallow** rereads headers and up to 64 KB of image data. **Refresh deep** reads each
supported media file in full. Clearing a volume's cache keeps its known paths,
move history and actual files.

Enter an absolute folder path and choose **Back up all data** to save a
timestamped SQLite snapshot of every volume's local cache and move history.
To reload it, enter the snapshot's full path and choose **Restore backup**.
The app checks the backup and saves a recovery copy before replacing the
active database contents. Restoring leaves media files, separate NAS databases
and app settings unchanged. It cannot reverse file moves.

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

Scans never enter Synology's `@eaDir` (thumbnails), `#recycle` and
`#snapshot` folders, macOS `.Spotlight-V100`, `.Trashes` and `.Trash` folders,
or DeDupe2's own `.dedupe2` folder.

## Synology

Proving duplicates reads every byte of each candidate once; for a 2 TB
share over the network that is hours. `dedupe2-hasher` does the reading on
the NAS instead, at disk speed, and the Mac uses its results.

It only reads photos and only writes inside `<share>/.dedupe2/`: the share
id (`volume-id`) and the results (`hashes.sqlite`).

1. **Find the CPU**: DSM → Info Center, or `uname -m` over SSH. Most "plus"
   models are `x86_64`; many value models are `aarch64`.
2. **Build a static binary on the Mac** (needs only Docker):
   ```bash
   scripts/build-nas.sh            # x86_64
   scripts/build-nas.sh aarch64    # ARM models
   ```
   The binary is `target/linux-<arch>/dedupe2-hasher`. It is fully static,
   so nothing needs installing on DSM; it is tested on Debian (glibc), the
   same kind of system DSM is. The first build takes about 10 minutes on an
   Apple Silicon Mac (the x86_64 build runs under emulation); later builds
   reuse cached crates.
3. **Enable SSH**: DSM → Control Panel → Terminal & SNMP → Enable SSH
   service. Copy the binary to a folder outside the photo share, for
   example `scp target/linux-x86_64/dedupe2-hasher you@nas:~/bin/`
   (`/volume1/homes/you/bin/`), then
   `chmod +x ~/bin/dedupe2-hasher`.
4. **First run**, at low priority so the NAS stays responsive. `--init`
   creates the share id the first time (later runs don't need it):
   ```bash
   nice -n 19 ionice -c3 ~/bin/dedupe2-hasher /volume1/photos --init
   ```
   Progress goes to stderr every few seconds (files done, MB/s), then a
   summary: files, reused, computed, unreadable, elapsed. Options:
   `--shallow-only` (the quick 64 KB stage only), `--threads N` (files at
   once; about one per disk is a good start on a NAS). Without `--init` on
   a share that has no id it stops and says so. Exit code 0 on success.
5. **Keep it current**: DSM → Control Panel → Task Scheduler → Create →
   Scheduled Task → User-defined script, nightly, as a user who can read
   the share and write its `.dedupe2` folder:
   ```bash
   nice -n 19 ionice -c3 /volume1/homes/you/bin/dedupe2-hasher /volume1/photos
   ```
   Reruns only read new or changed files, and an interrupted run picks up
   where it stopped.

**On the Mac** nothing needs setting up. Mount the share as usual
(`/Volumes/photos`); the Mac reads the same `.dedupe2/volume-id`, so files
get the same names on both sides. Before a scan reads anything on the
share, the app imports the NAS's results for every file whose size matches
and whose modification time is within 1 second of what the NAS recorded;
those files are not read at all. Changed or new files are read on the Mac
as usual (or by the next NAS run). The share's database is opened
read-only and never modified; it is imported again only when it changes,
and skipped while the hasher is writing it.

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
- `src/hasher.rs`, `src/bin/dedupe2-hasher.rs`: the Synology hasher; `src/hashing/share.rs`: the Mac importing its results

One commit only reformats the code. To keep it out of `git blame`:

```bash
git config blame.ignoreRevsFile .git-blame-ignore-revs
```
