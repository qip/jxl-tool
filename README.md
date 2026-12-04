# jxl-tool

**Batch JPEG XL converter for photos, screenshots and comics.**

GUI and command line, for Windows, Linux and macOS. It uses the official libjxl encoder (`cjxl`).

- Converts images, whole folders and archives.
- Be Lossless: JPEGs shrink by about 20% and can be restored bit for bit.
- One [preset](#presets) switches to lossy, smaller or faster output. Every cjxl option can be set.
- Uses every CPU core.

![The queue while converting a photo folder, a screenshot folder and two comic archives](docs/screenshots/queue.png)

## Why jxl-tool?

- **Archives:**
  - zip/cbz, 7z/cb7, rar/cbr and tar are extracted to a folder, with images as `.jxl`.
  - Archives are processed in memory, with no temp files.
  - Nested archives and archives with passwords work too.
- **Metadata:**
  - Exif and XMP stay readable by ExifTool and viewers.
  - PNG text, such as AI prompts and ComfyUI workflows, moves into XMP.
  - Lossy files keep the exact color profile.
- **Dates:**
  - every output keeps its source's dates, and so do folders.
- **Originals:**
  - They are kept by default.
  - If you remove them, each lossless result is verified first.
  - Originals whose metadata would be lost are always kept.
- **Probe:**
  - Encode a few samples to see the saving and the time.
  - Compare settings side by side.
  - Folders that won't shrink can be skipped automatically.
- **Less stress with HDD:**
  - Each disk is handled in its own queue, and read/write in batches.
  - You can stop at any time and resume later.

## Install

1. **Download jxl-tool** from the [Releases page](../../releases/latest) and unpack it anywhere.
   You don't need to install anything or have admin rights.

   | System | File |
   |---|---|
   | Windows 10/11, 64-bit | `jxl-tool-windows-x64.zip` |
   | Linux, x86-64 | `jxl-tool-linux-x64.tar.gz` |
   | macOS, Apple silicon | `jxl-tool-macos-arm64.tar.gz` |

   It contains three programs:
   - `jxl-tool-gui`: the window;
   - `jxl-tool`: the command line;
   - `jxl-repair`: fixes files converted earlier ([see below](#fixing-files-converted-earlier-jxl-repair)).

2. **Get the JPEG XL encoder** (`cjxl` and `djxl`, from libjxl). jxl-tool looks for them next to
   its own programs first, then on your PATH.
   - **Windows:** download `jxl-x64-windows-static.zip` from the
     [libjxl releases](https://github.com/libjxl/libjxl/releases/latest). Copy `cjxl.exe` and
     `djxl.exe` into the jxl-tool folder.
   - **macOS:** `brew install jpeg-xl`
   - **Linux:** your distribution's package (`libjxl-tools` on Debian/Ubuntu, `libjxl-utils` on
     Fedora), or the static build from the
     [libjxl releases](https://github.com/libjxl/libjxl/releases/latest).

   jxl-tool is tested with libjxl 0.13. With an older cjxl, options it doesn't know are grayed
   out. **Settings → Tools** shows which cjxl and djxl were found.

3. *Optional:* `bsdtar` reads rarer archive types such as tar.xz and tar.zst. Windows already
   has it; on Linux install `libarchive-tools`.

> **macOS:** the programs aren't signed. If macOS refuses to open them, run
> `xattr -dr com.apple.quarantine` on the unpacked folder once.
> **Linux:** the GUI needs a desktop session (X11 or Wayland).

## Quick start

1. Start **jxl-tool-gui**.
2. Drag photos, folders or archives onto the window, or use **Add files…** / **Add folder…**.
3. Converting starts right away. The queue shows the progress, and the log below it says what
   happened to each item.

Afterwards:
- `IMG_2041.jpg` has an `IMG_2041.jxl` beside it, with the same dates.
- `Space Cats Vol 1.cbz` has been extracted into a `Space Cats Vol 1` folder beside it, with its
  pages as `.jxl`.
- Your originals are untouched, unless you change that under [Originals](#originals).

To set things up before anything runs:
1. Untick **Auto-start**.
2. Add everything.
3. Check it with [Probe](#probe-try-settings-before-converting).
4. Press **Start**.

### What you get

| You add | You get |
|---|---|
| An image, `photo.jpg` | `photo.jxl` in the same folder, with the same dates. |
| An archive, `comic.cbz` | The archive extracted into a folder `comic` next to it. Images become `.jxl`, and other files are extracted as they are. If everything in the archive is inside one folder, that folder's name is used. |
| A folder | Every image in it and its subfolders converted in place. Archives in it are converted too. |

- Archives are extracted, not repacked: you get a folder, and the archive itself stays as it is.
- If the JPEG XL file wouldn't be smaller, the original is kept. Inside an archive, the original
  image is extracted into the folder.
- Images that already have their `.jxl` are skipped. You can stop at any time and add the same
  folder again later to carry on.
- To put the results somewhere else, set an output folder in **Settings → Formats & output**.
  Your folder structure is copied there.

### What gets converted

| Input | How |
|---|---|
| JPEG | By preset, or default lossless transcode: about 20% smaller. `djxl photo.jxl photo.jpg` gives back the identical file. |
| PNG, APNG, GIF, BMP, TIFF, lossless WebP, TGA, QOI, PNM | By preset, or default lossless, with identical pixels. Animations are kept. |
| Lossy or animated WebP, multi-page TIFF, existing `.jxl` | Left alone. |

### Presets

Lossless is the default. You can pick another preset in **Settings → Encoding**, or for a single
job (right-click → Preset):

| Preset | What it does |
|---|---|
| Lossless e7 (default) | Lossless, effort 7: a good balance of size and speed. |
| Lossless fast e3 | Lossless and faster, with slightly larger files. |
| Archive e9 | Lossless with the smallest files, but much slower. |
| Lossy d1.0 (JPEG lossless) | JPEGs are still transcoded losslessly. Other still images become lossy at distance 1.0, which looks the same for most images. |
| Photo lossy d1.0 | JPEGs and other still images become lossy at distance 1.0. Files are much smaller, but the originals can't be rebuilt. |

Animations stay lossless with every preset.

To make your own preset:
1. Choose cjxl options in **Settings → Encoding**, for example effort, distance or quality, or
   progressive decoding.
2. Set them separately for JPEGs, other still images and animations.
3. Press **Save as preset**.

[Probe](#probe-try-settings-before-converting) a job first to see what a preset would save.

## The queue

- **Order and priority:** drag rows to reorder them. Right-click a row for:
  - priority (high / normal / low);
  - moving it to the top or bottom;
  - a preset for that job only;
  - a password;
  - pause, cancel, retry or remove;
  - showing it in its folder.
- **Shift-drop:** hold Shift while dropping to choose the priority, preset and archive passwords
  for those items.
- **Workers and CPU:** *Workers* is how many images are encoded at once. *CPU* is their priority.
  Both apply immediately. The default, *Below normal*, keeps your computer responsive.
- **Pause and Stop:** *Pause* lets running images finish and starts nothing new. *Stop* stops
  everything and puts running jobs back in the queue.
- **Saved queue:** the queue is saved when you close the window and comes back the next time.
- **One window:** starting `jxl-tool-gui` with files, or dropping files onto its icon, adds them to
  the window that is already open. On Windows, **Settings → Tools** can add jxl-tool to Explorer's
  **Send to** menu.
- **Log:** filter it by level or search it. **Export report…** saves a list of every file with its
  sizes and result, as CSV or JSON.

## Probe: try settings before converting

![Probe window comparing three effort levels on a photo folder](docs/screenshots/probe.png)

Select a job and press **Probe**, or double-click the job. At the bottom, choose how many random
samples to try. Then press one of the two buttons:

- **Probe current setting** encodes the samples in memory, without writing anything. It projects
  the output size, saving and time for the whole job.
- **Probe N settings comparison** runs the same samples with every ticked preset side by side.
  You can also try option values such as `effort=5,7,9`. Press **Use for this job** next to the
  one you like.

Probing the same job again uses the same samples, and reuses earlier results. Probing again, or
adding a setting to a comparison, only encodes what's new.

**Probe gate** (*Settings → Probe gate*) probes every folder and archive automatically before
converting it. If it wouldn't save enough (10% by default), the job is skipped, or it waits for
your decision. This helps with collections of images that are already well compressed.

## Settings

![Settings panel, Encoding tab](docs/screenshots/settings-encoding.png)

Changes are saved automatically and apply to jobs that start afterwards.

| Tab | What's there |
|---|---|
| Encoding | Presets: pick one, save your own, rename (✏) or delete (🗑). Every cjxl option, set separately for JPEGs, other still images and animations, and the exact cjxl command line. |
| Formats & output | Which formats to convert, PNG text, color profiles and IPTC. Output folder, what to do when the output already exists, the smallest saving worth keeping, and archive options. |
| Probe gate | Automatic probing, and skipping jobs that wouldn't shrink enough. |
| Originals | Keep, move to the Recycle Bin, or delete; verification. See [Originals](#originals). |
| Passwords | Saved passwords for encrypted archives. |
| Performance | Workers, threads, memory, and reading and writing in batches (for hard disks). |
| Tools | Where cjxl, djxl and bsdtar are; the Windows *Send to* shortcut. |

## Originals

![Settings panel, Originals tab](docs/screenshots/settings-originals.png)

By default jxl-tool never touches your originals. In **Settings → Originals** you can choose to
move them to the Recycle Bin (trash) or delete them after a successful conversion. Even then:

- An original is removed only when its file converted without errors. For an archive, every file
  in it must have converted without errors.
- **Verify** (on by default) checks lossless results first: djxl must rebuild the identical JPEG,
  or the pixels must match. Lossy results can only be checked for decoding.
- Some originals have metadata that would be lost, for example IPTC captions in a lossy
  re-encode, or a color profile that couldn't be kept. The log shows a warning, and those
  originals are kept. So is any archive that contains such an image.
- Network and removable drives have no Recycle Bin. There, "Recycle Bin" moves originals into a
  `jxl-recycled` folder inside the job's folder, keeping their paths. You can move them back, or
  delete the whole folder at once.

## Metadata and dates

- **Dates:** each output gets the modified, accessed and (on Windows) created time of its source.
  Files from archives get the dates stored in the archive. Folder dates are restored after
  writing.
- **Exif, XMP and color profiles** are kept, stored so that ExifTool and common viewers can read
  them.
- **PNG text**, such as Stable Diffusion prompts or ComfyUI workflows, would be silently dropped
  by cjxl. jxl-tool moves it into the XMP metadata instead.
- **IPTC** (captions and keywords from older photo software) has no place in JPEG XL. A lossless
  JPEG transcode keeps it for the rebuilt JPEG. Otherwise the log says which fields would be lost.
  **Carry IPTC into XMP** (*Formats & output*) keeps a copy in the XMP.

## Encrypted archives

Zip, 7z and RAR archives with passwords are supported.
- **Saving passwords:** add them in **Settings → Passwords**. They are tried in order, and the one
  that works is remembered for that archive.
- **No match:** an archive that no saved password opens shows **Needs password**. Type the
  password in, and every other archive waiting for a password is retried too.
- **Storage:** on Windows the list is encrypted for your Windows account. Elsewhere it is a file
  only you can read.
- **Privacy:** passwords never appear in logs or reports.

## Command line

`jxl-tool` does the same from a terminal or a script, with the same settings as the GUI.

```sh
jxl-tool convert D:\Photos                    # convert a folder and its subfolders
jxl-tool convert --preset "Photo lossy d1.0" --originals recycle D:\Photos
jxl-tool probe --compare effort=5,7,9 "D:\Comics\Vol 1.cbz"
jxl-tool scan D:\Photos                       # count images and estimate; writes nothing
jxl-tool enqueue D:\Photos\New                # add to the open window
```

| Command | What it does |
|---|---|
| `convert PATH...` | Convert files, folders and archives |
| `probe [-n N] [--compare effort=5,7,9] [--compare-presets A,B] PATH...` | Encode samples and project the result; writes nothing |
| `scan PATH...` | Count images per format, with sizes and an estimate |
| `enqueue PATH...` | Add to the running window (starts it if needed) |
| `presets [rename OLD NEW]` | List or rename presets |
| `passwords list \| add PW \| remove N \| clear` | Saved archive passwords |
| `options [--all]` | Every cjxl option, and whether your cjxl supports it |
| `config show \| path \| init` | The settings file |

Common `convert` options (`jxl-tool convert --help` lists them all):

| Option | Meaning |
|---|---|
| `--preset NAME`, `-e N`, `--opt [group:]key=value` | Encoding settings. Any cjxl option, e.g. `--opt progressive`, `--opt jpeg:epf=2` |
| `--originals keep\|recycle\|delete`, `--no-verify` | What happens to originals |
| `--out DIR`, `--existing skip\|overwrite\|rename` | Where outputs go |
| `--probe-gate --min-saving 10` | Skip folders and archives that wouldn't shrink enough |
| `--password PW`, `--password-file FILE` | Passwords for encrypted archives |
| `-j N`, `--priority idle\|below\|normal` | Workers and CPU priority |
| `--report out.csv`, `--json`, `-q`, `-v` | Reporting |

The exit code is 0 when everything converted, 1 if some files failed, and 2 on errors.
`jxl-tool config path` shows where the settings file is.

## Fixing files converted earlier: jxl-repair

Files made with plain cjxl, or with older versions of this tool, can have problems:
- metadata that many programs can't read (Brotli-compressed metadata boxes);
- lossy files without the JPEG's XMP;
- lossy files without the original's exact color profile.

`jxl-repair` fixes them in place and keeps their file dates. It needs the originals:

```sh
jxl-repair D:\Photos                          # originals next to the .jxl files
jxl-repair E:\Out --sources D:\Photos         # outputs were written to another folder
jxl-repair --archives D:\Comics               # originals in the archives the folders came from
jxl-repair -n D:\Photos                       # only show what would change
```

## FAQ

**Can I get my JPEGs back?**
Yes, with the default lossless transcode. `djxl photo.jxl photo.jpg` rebuilds the original file
bit for bit, metadata included.

**What can open JPEG XL files?**
macOS 14 and later (Finder, Preview, Photos, Safari) can. On Windows and Linux, viewers and editors
such as XnView MP, ImageGlass and Krita can too.

**It says cjxl wasn't found.**
Put `cjxl` and `djxl` next to the jxl-tool programs or on your PATH, then press **Detect again**
in **Settings → Tools**.

**My computer feels slow while converting.**
Lower **Workers**, or set **CPU** to *Idle*.

**An archive shows "Needs password".**
Right-click it and choose **Set password…**.

**Some files were "kept" instead of converted.**
Their JPEG XL version wasn't smaller, so the original stays. Inside archives, the original is
copied into the folder.

**The GUI crashes under WSL (Windows Subsystem for Linux).**
WSLg's Wayland compositor has a bug at high display scaling. Start it with X11 instead:
`env -u WAYLAND_DISPLAY jxl-tool-gui`

**Where are the details?**
See the [technical reference](docs/reference.md): archives, damaged files, scheduling, disk
access, metadata and every option.

## Building from source

You need Rust (stable). RAR support also needs a C++ compiler: MSVC Build Tools on Windows, g++
on Linux, or Xcode's command-line tools on macOS.

```sh
cargo build --release                                              # jxl-tool, jxl-repair, jxl-tool-gui
cargo build --release --no-default-features --features rar --bins  # command-line tools only, no GUI libraries
cargo test                                                         # end-to-end tests need cjxl/djxl on PATH
```

## License

jxl-tool is released under the [MIT license](LICENSE).
- **RAR support** uses the UnRAR source code by Alexander Roshal, under the UnRAR license. It may
  be used to extract RAR archives, but not to re-create the RAR compression algorithm.
- **JPEG XL encoding** is done by libjxl's `cjxl` and `djxl` (BSD-3-Clause). They run as separate
  programs and are not included.
