# Issues

## 1. Recognise more folder-name date formats

**Status:** done (2026-11-16). Parser in `src/exif/folder_date.rs`; see
"Decisions" at the end of this issue.

When a file has no capture date of its own (EXIF, CIFF, RAW or XMP), or reading
its metadata times out, `creation_date()` falls back to a date taken from the
folder name (`folder_proxy_date` in `src/exif/mod.rs`). Organize,
Verify/rehome, the EXIF/copy step and Compare's dated originals all rely on this
fallback.

### Recognised today

Only the file's immediate parent folder is checked:

- `YYYY/MM-DD description`, e.g. `2013/07-30 Hawaii`
- `YYYY-MM-DD description`, e.g. `2013-07-30 Hawaii`

### Should also be recognised

| Shape | Example | Date |
|---|---|---|
| Date not at the start | `Hawaii 2013-07-30` | 2013-07-30 |
| Underscore separators | `2013_07_30 Hawaii` | 2013-07-30 |
| Dot separators | `2013.07.30 Hawaii` | 2013-07-30 |
| No separators | `20130730 Hawaii` | 2013-07-30 |
| Day-first order | `30-07-2013 Hawaii` | 2013-07-30 |
| Year and month only | `2013-07 Hawaii` | 2013-07 (no day) |
| Month name with year | `July 2013 trip`, `Jul 2013` | 2013-07 (no day) |
| Day, month name, year | `30 July 2013`, `July 30 2013` | 2013-07-30 |
| Date folder further up the tree | `2013-07-30 Hawaii/raw/IMG.CR2` | 2013-07-30 |

### Design questions to settle

- **Ambiguous numeric orders.** `07-08-2013` is 7 August day-first but 8 July
  month-first. Pick a rule (e.g. day-first only when the first number is above
  12, otherwise unknown) or make the order a setting. Never guess silently.
- **Partial dates.** `2013-07` and `July 2013` have no day. Decide how they are
  represented (`CreationDate` currently holds a full date string) and how the
  destination template renders `DD` for them.
- **Searching ancestors.** Choose how far up the tree to look (nearest dated
  folder wins), and stop at the scan root so a date in a parent of the library
  doesn't leak into every file.
- **False positives.** Numbers that aren't dates: `IMG_20130730`-style names
  are fine, but `Trip 2013 - 1200 photos` or `Room 1012` must not parse as
  dates. Require plausible ranges (year 1900–2100, month 1–12, day valid for
  the month) and word boundaries.
- **Description extraction.** `folder_description` (`src/filemover/dates.rs`)
  strips a leading date to get the event name; it needs the same formats, so
  `Hawaii 2013-07-30` yields `Hawaii`.

### Done when

- Every row in the table above parses to the listed date, with a test per row.
- Ambiguous orders and non-date numbers have tests showing they stay unknown.
- The embedded file date still takes priority over any folder date.
- `folder_description` handles the same shapes.

### Decisions

- **Ambiguous numeric orders:** decided only when one part can't be a
  month: `30-07-2013` and `07-30-2013` are both 30 July. `07-08-2013` stays
  unknown; equal parts (`07-07-2013`) are fine. Not a setting: there's no
  silent guess to configure.
- **Partial dates:** stored as `YYYY-MM` in `CreationDate`. Templates drop
  `DD` along with one adjacent separator (`YYYY/MM-DD trip` gives
  `2013/07 trip`), and `organize_by_date` names the folder `MM-event`.
  Verify treats a month-only folder as matching any day of that month and
  measures distances from its first day. Verify still treats a month-only
  capture date as undated, since it isn't a real capture time.
- **Searching ancestors:** nearest dated folder wins, searching up to
  `FOLDER_DATE_LEVELS` (3) folders above the file. It doesn't stop at the
  scan root yet: dates are cached per file, independent of which scan asked,
  so a root-dependent answer would make the cache inconsistent. The depth
  limit is what stops a date far above a library from leaking into every
  file. Revisit if a real layout needs more depth.
- **False positives:** years 1900–2100, months 1–12, days that exist in that
  month (leap years included). A date must be bounded by the start or end of
  the name or by a non-letter, non-digit character, so `IMG_20130730`
  parses but `IMG20130730`, `201307301`, `Room 1012` and
  `Trip 2013 - 1200 photos` don't. A malformed full date isn't downgraded:
  `32 July 2013` and `2013-07_30` are unknown, not July. A full date
  anywhere in the name beats a month-only one; otherwise the leftmost date
  wins.
- **Description extraction:** `folder_description` removes the date
  wherever it sits, plus any punctuation that only belonged to the date, so
  `Hawaii 2013-07-30` and `trip (July 30, 2013) beach` give `Hawaii` and
  `trip beach`. An ambiguous name is kept whole (`07-08-2013 party`).
- **Embedded dates first:** unchanged. The folder name is only a fallback
  when the file has no date of its own, or reading it times out.

## 2. WP1 — One hashing service: every file hashed at most once, ever

**Status:** done (2026-12-13). Verified against the real app with a copy of
the real cache: 429,976 entries imported in about 4 s; a second start imports
nothing; compare → deep scan → purge proves and moves a byte copy and a
metadata-only variant (journaled `done` Purge events naming the keeper); a
second compare reads nothing (2 reused / 0 computed). Remaining follow-ups:

- No UI yet for deleting from purgatory (`delete_from_purgatory` exists and
  is tested) or for move events left pending after a crash that recovery
  couldn't settle.
- The database is about 7x the old snapshot (256 MB for 430,000 files),
  mostly full paths and indexes; storing folders once would shrink it.
- File names that aren't valid UTF-8 can't be named, so they show as
  unreadable in scans.
- The old cache sometimes stored folder-name dates; the import carries them
  in as embedded capture dates.

### Goal

One module owns all file identity and hashing. Every other module asks it
questions; none hashes a file itself. Per file:

1. **Who is it?** A globally unique, stable key: `(volume id, path relative
   to the volume root)`, plus its current `size` and `mtime`.
2. **Do we have the 64 KB hash?** No: read the headers plus the first 64 KB
   of image data, store the result. Yes and the file is unchanged: reuse it.
3. **Do we need the full record?** No: stop. Yes: one streaming read of the
   whole file computes everything that needs every byte, and stores it.
4. **Never again.** A stored result is reused until the file's size or
   mtime changes. Reruns, other tabs and the move-time proof all read it
   from the database.

### Defects found (2026-12-12) that this fixes

- **The 64 KB scan reads whole files.** `jpg`, `png`, `heic` and `raw`
  `image_data` all `std::fs::read` the entire file and then keep the first
  64 KB. Only movies read just the start. On a 2 TB share the "quick" pass
  reads all 2 TB.
- **Several paths bypass the cache entirely**, so the same file is hashed
  again:
  - `filemover::duplicates` (merge and consolidate grouping)
  - `filemover::organize`
  - `filemover::dedupe` (`find_duplicates`, `merge_dirs`)
  - the purge re-proof (`purgatory::prove_duplicate` -> `content_match`)
  - every `cache: None` branch in `scanner::scan` and `scanner::compare`
- **The full check can read a file twice:** whole-bytes hash first, then,
  if the bytes differ, a second read for the image-data hash.
- **Moving a duplicate re-reads it three times** (hash source, copy, hash
  copy), even when purgatory is on the same volume and a rename would do.
- **Network shares have no stable identity.** An SMB mount has no volume
  UUID, so the key falls back to `mount:/Volumes/<name>`, which changes when
  macOS mounts the share as `<name>-1`.

### Design

**Identity**
- Local volumes keep using the volume UUID (boot volume: the Data volume
  UUID, as today).
- Network shares get a marker file `.dedupe2/volume-id` at the share root
  holding a random UUID, created once with the user's consent. Fallback
  without it: `smb://<server>/<share>`, normalized. The Synology hasher
  (issue 3) reads the same marker, so both sides use the same key.
- Relative paths are stored Unicode NFC-normalized with `/` separators.
  macOS and Linux can spell the same accented name differently.

**Stages** (all in a new `hashing` module)

| Stage | Reads | Produces |
|---|---|---|
| Stat | metadata only | size, mtime, file id |
| Shallow | headers + first 64 KB of image data (bounded, seek-based) | 64 KB image-data hash, decoded flag |
| Full | every byte, exactly once, streamed | whole-file hash, full image-data hash (metadata stripped), embedded capture date |
| Decoded (on demand) | full decode | pixel key, pHash, dHash, chroma (Similar tab and pixel-equality only) |

- Hashes stay compatible with the existing cache (about 430,000 files, 64-bit
  seahash): the 64 KB hash keeps its exact definition and algorithm. The
  full stage stores the whole-file and image-data hashes both as seahash and
  as BLAKE3-256.
- A proof uses BLAKE3 when both files have it, otherwise seahash, which is
  what the app relies on today. BLAKE3 values fill in as files are fully
  read again.

**Store**
- Move from the in-memory bincode snapshot (rewritten whole every 60 s) to
  SQLite: one row per `(volume_id, rel_path)`, written as results arrive.
  Nothing is lost on a crash, saves don't grow with library size, and the
  Synology hasher can write the same schema.
- Import the existing cache once (dates and perceptual layers).

**API**
- `hashing::shallow(&FileRef)`, `hashing::full(&FileRef)` and
  `hashing::decoded(&FileRef)` return stored results or compute and store
  them.
- Batch forms run in parallel with progress.
- The raw hash functions in `image_reader` become private to `hashing`, so
  the compiler rejects any new code that hashes behind the service's back.

**Proof and moves**
- Duplicate proof compares stored full hashes; nothing re-reads.
- At move time a pair is re-checked by a fresh `stat`: the keeper still
  exists, and both files' size and mtime still match the stored record.
  This replaces today's re-read. It's a deliberate choice: "never hash
  again", accepting that a rewrite which preserves both size and mtime would
  go unnoticed.
- Same-volume moves are a no-replace rename (`renamex_np` with `RENAME_EXCL`
  on macOS, `renameat2` with `RENAME_NOREPLACE` on Linux): no bytes copied,
  nothing to verify. Cross-volume moves keep copy -> verify -> remove, and
  the verify hashes only the new copy against the stored hash.

### Database model (added 2026-12-12)

Facts about bytes are kept separate from where files are, and every action
is logged.

- **`contents`:** one row per distinct file content, keyed by size and the
  whole-file seahash, with the whole-file BLAKE3 digest filled in when known.
  Holds the image-data hashes (seahash and BLAKE3). A move never touches it,
  and copies share it.
- **`locations`:** one row per file instance. Holds:
  - a stable `id`;
  - `(volume_id, rel_path)` and the last `stat` (size, mtime, file id);
  - its 64 KB result, or why it is unreadable;
  - its embedded capture date and decoded data (pHash, dHash, chroma), so
    neither needs a full read first;
  - `content_id` once the full stage has run;
  - `state`: present, purgatory, gone or deleted;
  - for purgatory rows, `keeper_location_id`.

  A move updates the row's path; a copy adds a row with the same content.
- **`roots`:** folders marked `authority` (the library) or `candidate`
  (a share being merged in).
- **`events`:** append-only log of every move, copy, purge and delete:
  - time, run, operation and status (`pending` / `done` / `failed`);
  - from and to paths, and the location and content involved;
  - the keeper and a reason;
  - any error.

  It answers "where did this file go and why", drives the purgatory view,
  and makes undo possible.

Rules:
- Only proven duplicates enter purgatory, and only with a keeper: the
  location of the proven-identical copy that stays. Keepers are referenced
  by location id, so they survive later moves (for example, organizing the
  keeper into the authority tree).
- Originals move into the authority tree as transfer events. A unique file
  never goes to purgatory.
- **Safe delete.** A purgatory file may be deleted only while its keeper:
  - is present;
  - points at the same content;
  - still has the stored size and mtime;
  - is not itself in purgatory or deleted.

  The database never deletes the last present copy of a piece of content.
  A purgatory file failing these checks is flagged for restore.
- **Moves are journaled:** event `pending` -> filesystem operation -> event
  `done` plus location update in one transaction. On startup, pending
  events are reconciled against the disk:
  - a rename is atomic, so exactly one of the two paths exists;
  - an interrupted cross-volume copy is re-verified against the stored
    digest, then finished or rolled back.

Simplifications decided while planning:
- **The old cache is imported, not discarded** (changed 2026-12-12 at the
  user's request). For every entry whose volume can be named, the import
  brings over:
  - the stat stamp;
  - the 64 KB hash (decoded files only; the old fallback for undecodable
    files hashed the whole file and isn't comparable);
  - the whole-file and image-data seahash;
  - dates and perceptual data.

  Entries are validated by size and mtime like any other, so changed files
  are re-read. Old `mount:` keys of shares not mounted at import time are
  imported when the share next appears; the old snapshot file is kept until
  every volume key is imported. The old pixel keys are dropped (no longer
  used).
- **The proof drops the decoded-pixel layer.** Proven = equal whole-file
  digest, or equal full image-data digest. Pixel-equal files with
  different encodings stay unproven, the safe direction. Decoding remains
  for the Similar tab.

### Done when

- A counting reader in tests proves:
  - the shallow stage reads at most headers + 64 KB per format;
  - the full stage reads each byte once;
  - a second run over unchanged files reads zero bytes.
- No module outside `hashing` can call a file-hash function (enforced by
  visibility).
- Every flow (compare, sets, deep scan, merge, consolidate, organize,
  similar, verify, purge) goes through the service, with tests.
- A share remounted under a different `/Volumes` name keeps its cache.
- Purging a proven duplicate reads no file content, and moves it by rename
  on the same volume.
- The never-purge-unproven rule still holds: purge only on matching full
  hashes plus an unchanged size and mtime.
- Location rows keep their id across moves; copies share a content row;
  every move, purge and delete is in `events`.
- A purgatory file can't enter without a keeper, and can't be deleted when
  its keeper is missing, changed, in purgatory or deleted. Tests cover
  each refusal.
- An interrupted move (pending event) is reconciled on startup, for both
  rename and cross-volume copy, with tests for each crash point.
- The existing cache is imported: a previously hashed, unchanged file needs
  no reads after the import, and the new 64 KB and full seahash values are
  identical to the old code's for every test fixture.

## 3. WP2 — Hash the Synology share on the Synology

**Status:** implemented and tested on macOS (532 tests) and on Linux (528
tests, in Docker, 2026-12-13). The static x86_64 binary is built with
`scripts/build-nas.sh`. It was run on Debian (glibc) against a sample share:
it refuses without `--init`; it skips `@eaDir` and `#recycle`; a rerun reads
nothing; it leaves a single-file database. Still to verify on the real NAS
(below). Depends on issue 2 (the hashing service, the SQLite
store and the shared volume identity).

Done:
- **Share-rooted identity:** `Identity::with_root(root, VolumeId)` names
  everything under `root` relative to it with that id, so
  `/volume1/photos/2020/a.jpg` on the NAS and `/Volumes/photos/2020/a.jpg`
  on the Mac are both `share:<uuid>` + `2020/a.jpg` (NFC). On the Mac an SMB
  mount with a marker already resolves to `share:<uuid>` relative to the
  mount point (unchanged). `HashService::with_identity` builds a service
  over it.
- **Exclusions:** `collect_image_files` and the library-merge walk skip
  `@eaDir`, `#recycle`, `#snapshot` and `.dedupe2` (case-insensitive).
- **`dedupe2-hasher <share-root> [--init] [--shallow-only] [--threads N]`**
  (`src/hasher.rs`, `src/bin/dedupe2-hasher.rs`): needs
  `.dedupe2/volume-id` (created only with `--init`; a marker that isn't a
  UUID is never overwritten); refuses a database recording another share
  id; full stage by default, plus capture dates from the in-process
  readers only (no exiftool; "no date" is not stored, so the Mac's exiftool
  still gets a chance). Progress on stderr every 5 s, a final summary,
  exit 0 / 1 (fatal) / 2 (usage). Ends with a WAL checkpoint and
  `journal_mode=DELETE`: one file, no `-wal`/`-shm`.
- **Mac import** (`HashService::use_share_results`, called by scans, the
  date verify and the Similar scan): opens the share database with
  `mode=ro&immutable=1`; requires its `meta.share_id` to equal the Mac's
  volume id; imports rows (stat, shallow, unreadable, capture date,
  content with seahash + BLAKE3) only for files the Mac sees with the same
  size and an mtime within ±1 s, storing the Mac's own stat; fills only
  missing results of unchanged Mac rows, replaces outdated ones, never
  touches purgatory/deleted rows, refuses rows contradicting stored hashes.
  Skipped while the hasher writes (`-wal`/`-journal` present, or the file
  changes during the read) and when corrupt (warning). Re-imported only
  when the database's size or mtime changes (schema v2 `share_imports`, per
  folder).
- Tests: identity from two "mount points", the hasher on a fixture share
  (skipped folders, refusals, writes only inside `.dedupe2` by tree
  snapshot, resumable, single-file database, binary exit codes, dates
  without exiftool), the Mac import (reused with no reads, changed files
  re-read, tolerance, wrong share id, corrupt database, byte-for-byte
  read-only, re-import on change only), and `scan_trees` reporting
  0 computed for a pre-hashed share. The suite also passes with no
  exiftool or diskutil on PATH.

Still to do on the real NAS:
- Build for `x86_64`/`aarch64` musl with `cargo zigbuild` (not compiled
  for Linux here; the Linux-only code is `#[cfg]`-gated, and the lib's
  bundled SQLite and image crates must cross-compile).
- Measure mtime agreement (NAS `stat` vs Mac over SMB) to confirm ±1 s is
  enough and not too loose; and that the share's own `stat` doesn't change
  for files the Mac merely read.
- Confirm the Mac sees `.dedupe2/volume-id` at the SMB mount root (a mount
  of a subfolder of the share won't), and that an SMB mount reports the
  database's size/mtime changes after a nightly run.
- Hash speed (BLAKE3 + seahash) on the NAS CPU; pick `--threads`.
- Permissions: the scheduled task's user needs read on the share and
  write on `.dedupe2/` only; files it creates must stay readable over SMB.

### Goal

Proving duplicates needs every byte of each candidate read once. On a 2 TB
share over 1 GbE that's 4–5 hours of network transfer. Run the full-hash
stage on the NAS instead: it reads at local disk speed, unattended, and only
the results reach the Mac.

### Design

- **`dedupe2-hasher`:** a second binary in this crate, built on the same
  `hashing` module (no web UI, no network listener). It walks a share,
  computes the shallow and full stages, and writes them to the share's own
  store at `<share>/.dedupe2/hashes.sqlite`, keyed by the share's
  `.dedupe2/volume-id`. It only reads files and writes inside `.dedupe2/`.
- **The Mac uses those results.** When a scan reaches a share whose root
  has `.dedupe2/hashes.sqlite` with a matching volume id, the app imports
  rows whose relative path, size and mtime match what it sees over SMB.
  Those files cost no reads. Changed or new files are hashed on the Mac as
  usual, or by the next NAS run.
- **Skip Synology system folders:**
  - `@eaDir`: Synology's own thumbnails, which would otherwise look like
    thousands of photos;
  - `#recycle` and `#snapshot`;
  - `.dedupe2`.

  The Mac-side scan should skip the same folders.

### Installing it on the Synology

1. Find the CPU: DSM -> Info Center, or `uname -m` over SSH. Most "plus"
   models are `x86_64`; many value models are `aarch64`.
2. Build a static binary on the Mac:
   ```
   cargo zigbuild --release --bin dedupe2-hasher --target x86_64-unknown-linux-musl
   ```
   Use `aarch64-unknown-linux-musl` for ARM models. Static musl means
   nothing to install on DSM.
3. In DSM: Control Panel -> Terminal & SNMP -> **Enable SSH**, then copy
   the binary to a folder outside the photo share, e.g.
   `/volume1/homes/<you>/bin/`.
4. Run it once, at low priority so the NAS stays responsive:
   ```
   nice -n 19 ionice -c3 ~/bin/dedupe2-hasher /volume1/photos
   ```
5. To keep it current: DSM -> Control Panel -> Task Scheduler -> Create ->
   Scheduled Task -> User-defined script, running the same command nightly.
   Later runs only hash new or changed files.

Docker (Container Manager) also works on models that support it, but a
static binary runs on every model and has fewer moving parts.

### Risks to verify on the real NAS

- **mtime agreement:** the NAS's local `stat` and the Mac's SMB view must
  report the same mtime, or every import misses. Measure both and compare
  at the precision SMB preserves.
- **Unicode filenames:** names written from macOS may be NFD on disk.
  Normalize to NFC on both sides (part of issue 2).
- **Hash speed on low-end CPUs:** BLAKE3 on an ARM or Celeron NAS may be
  slower than its disks. Measure; use one thread per disk.
- **Permissions:** the account running the hasher needs read access to the
  share and write access to `.dedupe2/` only.

### Done when

- `dedupe2-hasher` builds for `x86_64` and `aarch64` musl, with a
  documented install.
- A Mac scan of a share the NAS has hashed reads zero bytes for unchanged
  files, verified by the counting reader from issue 2.
- `@eaDir`, `#recycle` and `#snapshot` are skipped on both sides.
- The README gains a "Synology" section.
