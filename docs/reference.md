# jxl-tool: technical reference

How jxl-tool behaves in detail: archives, scheduling, disk access, metadata and the full option
lists. For installing and everyday use, see the [README](../README.md).

Programs: `jxl-tool-gui` (GUI), `jxl-tool` (command line) and `jxl-repair`, all on the same engine.
Archives are read **in memory**: nothing is extracted to disk before encoding, and each archive
becomes a folder of `.jxl` files.

## What it does with each file

| Input | Default |
|---|---|
| JPEG | Lossless transcode (`-j 1`): `djxl` rebuilds the identical JPEG. Exif, XMP, ICC and other markers are kept. |
| PNG / APNG, GIF (animation kept), PNM/PAM/PFM | Lossless (`-d 0`), piped straight to cjxl |
| BMP, TIFF (first page), lossless WebP, TGA, QOI | Decoded in memory, then lossless |
| Lossy or animated WebP, multi-page TIFF, existing `.jxl` | Left as they are |

- **PNG text chunks** (`parameters`, `prompt`, `workflow`, `Comment`…): cjxl silently drops them,
  so the tool moves them into the XMP packet first (`jxltool:PNGText`, plus standard fields for
  Title/Author/Description/Copyright/Software/Creation Time). Options: carry into XMP (default),
  drop, or skip such files.
- **Larger output**: if the JXL isn't smaller (or saves less than *Minimum file saving*), the
  original is kept. Inside archives the original bytes are written to the output folder instead.
- **Timestamps**: modification, access and (Windows) creation time are copied to the output;
  archive entries get their own times from the archive (NTFS/extended/DOS times in zip, 7z
  FILETIMEs, RAR4/RAR5 extended times to 100 ns). Folder modification times are restored after writing.
- **Name clashes**: `a.png` + `a.jpg` in one folder become `a.png.jxl` + `a.jpg.jxl`.
- **Existing outputs**: skip (default) / overwrite / rename. Re-running a queue therefore resumes.
  An archive's existing output folder is checked file by file: missing files, and images whose
  conversion failed earlier (their original was written in their place), are converted into it.
  A complete folder is skipped without reading the archive. Images kept as originals on purpose
  (JXL not smaller) count as done.
- **Originals**: keep (default) / Recycle Bin / delete. Removal only happens after a fully
  successful file or archive; with *verify* (default) lossless results are checked first
  (JPEG: bit-exact reconstruction; other lossless: identical pixels). Lossy results can't be
  verified that way, so they are only checked for decoding. An original whose metadata is
  lost in the output (a warning in the log: IPTC in a lossy re-encode, an ICC profile that
  couldn't be kept) is kept, and so is an archive with any such image. A lossless JPEG
  transcode's IPTC also gets a warning (JPEG XL viewers don't show it), but it comes back when
  the file is converted back to JPEG, so that original can go.
  Network and removable drives have no Recycle Bin (Windows would delete for good): there
  *recycle* moves originals into a `jxl-recycled` folder in the job's folder (the folder added, or
  the folder of the file or archive added), under their own paths, so they can be moved back or
  deleted at once. The same happens when the Recycle Bin / trash refuses a file. Scans skip
  `jxl-recycled` folders.

### Archives

- Output folder: the archive's single top-level folder if it has one (`Comic Vol1.cbz` containing
  `Comic Vol1/…` → `Comic Vol1/`), otherwise the archive name. Work goes into
  `<name>.jxl-partial` and is renamed into place only when the archive finishes; canceled or
  aborted archives leave nothing behind.
- Non-image entries are copied, so the folder is complete. An image that fails to convert is
  also written as its original, logged as failed, and remembered, so checking that folder again
  retries it.
- Damaged archives: everything readable is still converted, and the job's counts show what
  wasn't ("… 1 failed, 2 archive errors"; the log names each file and archive).
  - A zip entry that can't be read (CRC error, bad header) is left out and counted as failed if
    it's an image; the archive's other files are converted.
  - An archive that breaks partway through (a damaged 7z/RAR block or tar header) keeps what was
    read before the break. Checking that folder again redoes only what is missing.
  - A zip whose central directory is missing or damaged (e.g. a download cut short: "Could not
    find EOCD") is read from the local header in front of each file, as 7-Zip does. That works
    with or without data descriptors, encrypted files take the password, and damaged stretches
    are skipped up to the next readable file. The files before the cut are converted; the one cut
    off counts as failed. Nested zips are recovered the same way.
  - An archive that can't be opened at all leaves no folder. A nested archive that can't be opened
    is copied as-is.
  - Either way the archive itself is never recycled or deleted, whatever the originals setting.
- Nested archives (zip/7z/tar inside an archive) are extracted in memory too (depth 4).
  **Nested RAR** can't be opened from memory (UnRAR only reads files), so it is copied as-is.
  On Linux, *Nested RAR via /dev/shm* (`--nested-rar-tmpfs`) processes it through tmpfs instead.
- Zip names that aren't UTF-8 (e.g. Japanese cp932, GBK) are detected automatically; override
  with `--zip-encoding`.
- Formats without a built-in reader (e.g. tar.xz, tar.zst) go through `bsdtar` (Windows ships it
  as `C:\Windows\System32\tar.exe`; on Linux install `libarchive-tools`). Encrypted archives
  that only bsdtar can read get their password on Linux; Windows `tar.exe` only reads a password
  from a console, so those fail there with a message saying so. Encrypted zip, 7z and RAR use the
  built-in readers on both systems.

### Encrypted archives

Zip (ZipCrypto and AES), 7z (including encrypted file names) and RAR are supported. Passwords are
tried in order: the job's own passwords, then the saved list. The one that works is remembered for
the rest of the archive and its nested archives. If none works the job shows **Needs password**;
in the GUI, entering one (and saving it) also retries every other job waiting for a password.

The saved list is stored in `passwords.dat` in the config folder: encrypted with DPAPI (tied to
your Windows account) on Windows, and a mode-0600 file on Linux. Passwords never appear in logs,
reports, the saved queue or JSON output.

## Probe, gate and estimates

- **Probe**: encodes a few random images of a job in memory and projects the output size, saving
  and time. *Probe* (toolbar, right-click menu, double-click) opens the probe window; at its
  bottom, set the number of *Random samples* and press *Probe current setting* (the settings
  the job will use) or *Probe N settings comparison* (the checked settings, side by side). The picks are pseudo-random but fixed (a
  hash of each file's path inside the job): probing again picks the same files, a larger number
  keeps them and adds more, and the gate and the CLI pick the same way. Results are kept for the
  session and reused when a file (same size and date) is probed again with the same options for
  its format group, so probing again, adding samples, or comparing settings that differ only in
  another group's options (e.g. JPEG options on a folder of PNGs) encodes only what's new. Reused
  rows show their time grayed out and don't count towards the speed estimates; *Forget earlier
  results* encodes and times everything again. *Compare* runs the same samples with the checked presets side by side. The preset
  that matches the job's current settings is prechecked; if none matches, *current settings* is
  offered as its own entry. Option values (`effort=5,7,9`, `lossless:distance=0,0.5,1`) are
  applied to each checked entry, and identical option sets run only once. "Use for this job"
  applies one. CLI: `probe --compare-presets current,A,B --compare effort=5,7,9`.
- **Gate** (Probe gate tab / `--probe-gate`): probes every folder and archive before converting
  and skips it (or holds it for your decision in the GUI) when the projected saving is below the
  threshold (default 10%). Sampling grows from 8 up to 32 images when the result is too close to
  call. *Per format group* can skip only, say, the PNGs of a folder. *Early abort* re-checks an
  archive after the first 10% of its images and discards the partial folder if it doesn't pay off.
- **ETA**: throughput is measured per format group and remembered between runs (`rates.json`).
- **Scanning and compression are shown separately**, each with its own average speed and time
  left. Scanning: "scanning N job(s), avg X files/s, ≈T left", from each disk's average scan time
  per job so far (disks scan in parallel). Compression: "compression avg X/s" counts only time
  when something is encoding, and its ETA covers the jobs already scanned ("for scanned jobs"
  while others are still being scanned). A job's elapsed time starts once its disk's scans are
  done (it shows "waiting for scans to finish" until then) and stops while it is paused, so
  pausing doesn't drag the average speed down. The CLI ends with both stages' times and speeds.
- Speeds, ETAs and finish times are worked out when something happens: a file finishes, a scan
  starts or ends, a job starts, ends or changes, or you change something. They hold in between
  rather than drifting with the clock, so an average speed doesn't sink while a file is being
  encoded and then jump when it's done. Elapsed times are clocks and keep running.

## Color profiles, XMP and IPTC

- **ICC in lossy outputs.** cjxl replaces a source's ICC profile with the nearest built-in color space when it encodes lossy. jxl-tool puts the source's exact profile back into the codestream header afterwards (the image data is not touched). Standard sRGB stays as cjxl's sRGB code, so ordinary photos decode the same everywhere. Note that djxl decodes a lossy file with an ICC profile to linear sRGB unless you ask for the original profile (`--color_space` / `--orig_icc_out`). Turn it off with "Keep the source ICC profile in lossy outputs" (Settings) or `--no-keep-icc`.
- **XMP in lossy JPEG re-encodes.** cjxl `-j 0` keeps the Exif but drops the JPEG's XMP; jxl-tool adds it back as a plain `xml ` box. Lossless transcodes are left as they are (changing their XMP would break the JPEG rebuild).
- **IPTC.** JPEG XL has no IPTC box. When a source's IPTC (Photoshop APP13 or TIFF tag) holds something its Exif/XMP doesn't, probe and convert log a warning naming the fields. With "Carry IPTC into XMP" (`--iptc-to-xmp`, off by default), the whole IIM block is stored base64 in the XMP as `jxliptc:IIM` (namespace `https://jxl-tool.invalid/ns/iptc/1.0/`). For lossless JPEG transcodes the IPTC is already inside the reconstruction data and comes back when converted back to JPEG.

## Repairing files already converted: `jxl-repair`

```
jxl-repair [-n] [--archives] [--sources DIR] [--iptc-to-xmp] [--no-icc] [-v|-q] <FILE|FOLDER>...
```
Fixes `.jxl` files in place. File times (modified, accessed, created), attributes and the folder's modified time stay as they were.
- Brotli-compressed Exif/XMP boxes (`brob`) become plain boxes, which ExifTool 12.x and most viewers read.
- Lossy outputs of JPEGs get the JPEG's XMP back.
- Lossy outputs get the original's ICC profile back (not sRGB).
- With `--iptc-to-xmp`, IPTC not already in Exif/XMP goes into the XMP.

Originals are found next to each file (`a.jxl` → `a.jpg`/`a.png`/…, `a.png.jxl` → `a.png`). If the outputs were written to another folder (`--out`), `--sources DIR` names the folder of originals that matches each given output folder: for `jxl-tool convert D:\Photos\Trip --out E:\Out`, run `jxl-repair E:\Out --sources D:\Photos`. With `--archives`, inside the archive an output folder was extracted from (`--password`, `--password-file`, saved passwords). `-n` shows what would change. Running it again changes nothing. Files whose original can't be found still get plain boxes.

## GUI

```
jxl-tool-gui [--priority high|normal|low] [--preset NAME] [PATH...]
```

- Drop files, folders or archives anywhere on the window; drop onto a row to insert there.
  Hold **Shift** while dropping to choose priority, preset and passwords for those items.
- Drag rows to reorder; right-click for priority, move, preset, probe, password, pause, cancel,
  retry, remove, show in folder. Double-click a row to open its probe window.
- Presets (Settings → Encoding): pick, save the current options as a new preset, rename (✏) or
  delete (🗑). Renaming keeps queued jobs that use the preset. Renamed or deleted built-in
  presets stay gone.
- Workers and CPU priority apply immediately, also to running encodes.
- Jobs run one after another (a folder's archives one by one). The next job starts when the
  current one has read all its input and what is left can't keep every worker busy. If workers
  have waited 3 s for a slow reader, the first queued job on a *different* disk starts alongside;
  a second job on the same disk never does.
- **Reads and writes in batches** (Performance settings; meant for hard disks):
  - *Reading*: files are read one after another (one read queue per disk) into the read-ahead
    memory (`--memory`, 1 GiB default) until the next one doesn't fit. Then the disk is left
    alone until the files waiting there are down to *Read next batch below* (`--refill`, 25% of
    the memory), or a worker runs out of work, and the next batch is read. Loose images (image
    files added one by one, or a folder without archives) fill it across jobs; archives still
    start one after another. A job whose files wait there shows **In memory**.
  - *Writing*: workers only encode. Everything to write (converted files, originals kept or
    written for failures inside archives, archive entries copied as they are) goes to one
    write queue, and a single writer writes it one item after another, in the order it came.
    Outputs wait in the read-ahead memory until they reach the *Write batch* (`--write-batch`,
    256 MB, at most half the memory), the encoders have nothing left to do while no read batch
    is running, or a job is stopped; then they are written in one go. While it writes to a
    disk, no read of that disk runs, and the other way round. A job whose outputs wait shows
    **To write**; it is done once they are written. Progress, speed and time left count a
    file when it is encoded, so they don't jump with each batch. Closing the tool writes what
    is queued first (outputs of a stopped archive are dropped with its partial folder).
  - *Disk I/O priority* (`--io-priority normal|low|very-low`, normal by default) for the tool's
    reading and writing. Windows: a priority hint on each file the tool opens (UnRAR and the
    tar fallback read at normal priority). Linux: the reading/writing thread's I/O class
    (best-effort lowest, or idle), which the BFQ scheduler honors.
  - The title counts jobs apart: "1 running, 5 in memory, 8 to write". A job's clock runs only
    while it is read or encoded, not while it waits in memory or in the write queue.
- **One reader per disk**: folder walks, archive listings and extraction, loose files and probe
  samples take turns on each source disk, so a disk never has more than one read stream (several
  at once mostly add seeks on a hard disk; on an SSD one stream is fast anyway). Different disks
  and network servers are read in parallel. "Disk" means the physical drive: two partitions of
  one drive take turns, and a volume spanning several drives (RAID, Storage Spaces, LVM/md)
  takes turns with each of them. Network paths (UNC, mapped drives, NFS/SMB/sshfs mounts) are
  grouped by server. The log says which disk a job reads from. Loose files are read one by one
  ahead of the encoders, within the memory budget. Newly added items are scanned (counts,
  archive listings; one scanner per disk) before any job reads that disk for compression. A
  reader waiting for memory (encoders behind, or its job paused) lets others use its disk
  meanwhile. Under WSL, `/mnt/c`-style drives can't be traced to a physical disk, so each
  counts as its own.
- **Auto-start** (next to Start/Stop, on by default): adding something starts converting right
  away. Turn it off to fill the queue first and press **Start** when ready. Items added while the
  queue is paused wait either way; items added while it is running join it.
- Only one window runs: starting `jxl-tool-gui` with paths, dropping files onto the exe, the
  *Send to* shortcut (Tools tab) or `jxl-tool enqueue` all add to the open window.
- The queue is saved and restored on the next start. Jobs still to do come back queued. Jobs
  that finished with errors or failed come back as they ended, with their counts and their
  error lines in the log again, ready to retry; retrying rescans them first. Done, skipped and
  canceled jobs are dropped, as with *Clear finished*.
- Log panel: filter by level, search, export a per-file report (CSV/JSON).

## CLI

```
jxl-tool convert [OPTIONS] PATH...      convert files / folders / archives
jxl-tool probe   [-n N] [--compare "effort=5,7,9"] [--compare-presets A,B] PATH...
jxl-tool scan    PATH...                 dry run: counts per format, sizes, estimate
jxl-tool enqueue [--priority P] [--preset NAME] PATH...   add to the running GUI
jxl-tool config  show|path|init
jxl-tool passwords list [--reveal] | add PW | remove N|PW | clear
jxl-tool options [--all]                 every cjxl option and whether your cjxl supports it
jxl-tool presets [rename OLD NEW]          list presets, or rename one (close the GUI first)
```

Common `convert` options (see `jxl-tool convert --help` for all):

| Option | Meaning |
|---|---|
| `-e N`, `--preset NAME`, `--opt [group:]key=value`, `--extra-args "…"` | Encoding. Groups: `jpeg`, `lossless`, `animated`. Any cjxl option, e.g. `--opt progressive`, `--opt jpeg:epf=2` |
| `--jpeg lossy --jpeg-distance 1` / `--lossy-distance D` | Lossy instead of lossless |
| `--probe-gate --min-saving 10 --gate-action skip` | Skip folders/archives that won't shrink enough |
| `--min-file-saving PCT` | Keep originals for files that save less |
| `--password PW` (repeat), `--password-file F`, `--no-saved-passwords` | Encrypted archives |
| `--originals keep\|recycle\|delete`, `--no-verify` | What happens to originals |
| `--existing skip\|overwrite\|rename`, `--out DIR` | Output placement |
| `-j N` (0 = one per physical core), `--threads N`, `--priority idle\|below\|normal`, `--memory MB`, `--refill PCT`, `--write-batch MB`, `--io-priority normal\|low\|very-low` | Performance |
| `--report out.csv`, `--json`, `--log FILE`, `-q`, `-v` | Output |

Exit code: 0 when everything converted, 1 if some files failed, 2 on errors.

Settings live in `%APPDATA%\jxl-tool\config.toml` (Windows) or `~/.config/jxl-tool/config.toml`
(Linux); command-line options override them for that run. `JXL_TOOL_CONFIG_DIR` points the tool at
another folder.

## Notes

- **Reading metadata back**: cjxl on its own stores Exif/XMP in Brotli-compressed `brob` boxes,
  which many readers can't open (e.g. ExifTool 12.40 finds no tags at all). This tool stores
  them as plain `Exif`/`xml ` boxes unless *Brotli-compress metadata boxes* is set to 1
  (`--opt compress_boxes=1`); that costs a few KB per file (more for big PNG text such as
  ComfyUI workflows carried into XMP). A JPEG's Photoshop/IPTC (APP13) and other markers have
  no JXL box: they are kept only for rebuilding the JPEG with `djxl`.
- Default workers: one per physical CPU core, each cjxl with 2 threads, at below-normal priority.
  Many processes with few threads beat a few processes with all threads: cjxl's threading helps
  a single image only partly. On a 24-core CPU, 24 × 2 transcoded 48 JPEGs in 0.71 s; 2 × 24 took
  2.39 s; 2 × 24 was also slower for lossless PNG (3.6 s vs 2.4 s). More threads per process only
  pay off when there are fewer images left than workers, so then the tool gives them out: when
  no other work is coming, the last images share the threads the workers would use (workers ×
  threads, at most one per CPU each). Large lossless PNGs on 24 cores: 1 image 2.0 s → 0.7 s,
  4 images (loose or in a zip) 2.05 s → 1.25 s, 8 images 2.3 s → 1.95 s; 48 JPEGs unchanged.
  This applies to a job made of a few files, not to the end of a long one (by then the other
  workers are still busy). With `--threads` 0 or -1, cjxl's own choice is left alone.
- A crashed cjxl/djxl (including DLL loader errors such as "entry point not found") is logged
  with the file's name and tried once more. On Windows the tool turns off the system's error
  dialogs for them, so a broken start fails at once instead of waiting for someone to click OK.
- cjxl/djxl/tar never outlive the tool, however it ends (closed, crashed, killed from Task
  Manager or with `kill -9`). On Windows the tool puts itself in a job object that kills its
  members when the tool goes, so each child is in it from its first instant, including one started
  at the very moment the tool is killed. Only Explorer ("Open folder") and the GUI started by
  `jxl-tool enqueue` are started outside it, since they are meant to stay open. On Linux each
  child is set to get SIGKILL when the tool ends.
- Memory: files read ahead, being encoded, and outputs waiting to be written all count toward the
  read-ahead memory (`--memory`, 1 GiB default); see *Reads and writes in batches*. Each output is
  written with a single write of its full size (no growing a file chunk by chunk).

## Building

Requires Rust (stable) and, for RAR support, a C++ compiler (MSVC Build Tools on Windows).

```
cargo build --release                         # both binaries
cargo build --release --no-default-features   # CLI only, no GUI and no RAR
cargo test                                    # unit + end-to-end tests (skipped without cjxl/djxl)
```

`cjxl` and `djxl` must be on PATH or next to the executables (tested with libjxl 0.13; options a
different cjxl doesn't know are detected and grayed out). `bsdtar` is optional.

## Linux

Tested on Ubuntu 24.04 (WSL 2) with the static libjxl 0.13 release and bsdtar 3.7.2: all tests
pass and the CLI gives the same results as on Windows (JPEG bit-exact, archive entry times, cp932
names, probe gate, recycle to the freedesktop trash, `passwords.dat` mode 0600).

- Build with `cargo build --release`. On Linux the RAR reader needs a C++ compiler (`g++`).
- The GUI needs the usual X11/Wayland client libraries. For X11 that includes
  `libxkbcommon-x11-0`, which minimal installs lack (desktop installs have it).
- **WSLg**: its Wayland compositor (weston) crashes as soon as the window sets its HiDPI mouse
  cursor (a WSLg bug, seen at 200% display scaling). Use X11 there:

  ```
  env -u WAYLAND_DISPLAY jxl-tool-gui
  ```
