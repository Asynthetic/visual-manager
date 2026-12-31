# Visual Manager architecture

## Legacy desktop implementation

`src/App.tsx` mounts `InfiniteCanvas`, which coordinates interaction, presentation, and media loading. Zustand separates session, settings, interaction, playback, and diagnostics. The Tauri invoke registry lives in `src-tauri/src/lib.rs`. The table gives the migration-facing interfaces. See [Engineering audit](../engineering-audit.md), [native video](../native-video-playback.md), and [benchmark evidence](BENCHMARKS.md) for more detail.

| Domain and maturity | Source and ownership | Boundary, failure mode, and disposition |
| --- | --- | --- |
| Spatial math and queries · implemented, unit/benchmark verified | `src/utils/viewportMath.ts` (`applyPanDelta`, `applyZoomAtPoint`), `src/utils/spatial.ts` (`querySpatialGridIndex`, `projectItemToScreen`), `src/components/useCanvasViewport.ts` | Camera maps viewport pixels to world coordinates. The grid produces candidates for rectangle queries. Layout changes incur index maintenance. Port tested geometry and keep the linear reference as the correctness oracle. |
| Canvas state · implemented, unit verified | `useCanvasSessionStore`, `useInteractionStore`, `CanvasMediaItem` | Session owns media IDs, layout, viewport and save status. Components own gesture lifecycle and presentation. Reconcile equivalent records to preserve identity. Port data and invariants, rebuild event handling for native input. |
| File access · implemented, desktop qualification pending | `src/utils/drag.ts` (`useTauriDrop`), `src/components/CanvasActions.tsx` (`onDropMedia`), `validate_media_source_path` in `src-tauri/src/lib.rs`, `src-tauri/capabilities/` | Tauri dialogs, drag/drop and persisted grants mediate access. Rust validates requested locators against application scope. Keep the desktop enforcement. Define explicit user-selected discovery roots in native code. |
| Ingestion and export · implemented, mixed verification | `probe_media_blocking`, `probe_image_blocking`, `generate_image_preview_blocking`, `generate_video_thumbnail_blocking`, and `export_video_blocking` in `src-tauri/src/lib.rs` | Metadata and preview operations use real media and can fail on missing, corrupt, unsupported, or ungranted files. Image work uses Rust `image`. Video tooling invokes FFmpeg/ffprobe. Extract `&Path`-based probe/preview functions with explicit cache roots and cancellation. Keep transport-level scope checks in current wrappers. |
| Scheduling and cache · implemented, targeted Rust tests | `src/utils/media.tsx` (`useDecodeArbiterFeeder`), `src-tauri/src/decode_arbiter.rs` (`DecodeArbiter`, `record_generation`), media cache in `src-tauri/src/lib.rs` | Viewport generations stop stale requests from displacing newer requests. Preview work distinguishes visible, prefetch, and background priorities. The cache tracks age and bytes under the Tauri app cache directory. Extract scheduling policy after a measured workload establishes the native queue and eviction requirements. |
| Native image and video rendering · experimental | `NativeImageSurface`, `NativeVideoSurface`, `useNativeVideoManifest`, `src/workers/`, `src-tauri/src/native_video/{controller,worker,frame_packet,profile}.rs` | The frontend builds a visible-video manifest. The Rust controller allocates work, workers decode FFmpeg YUV420 frames, the broker dispatches pooled SVF1 packets, and the WebView worker composites them. Queue pressure can drop stale frames. Preserve the browser path for fallback. Extract frame ownership and policy first, then qualify platform-specific presentation without the WebView. |
| Persistence · implemented, unit verified | `src/utils/fs.ts` (`getCanvasConfigData`, `loadCanvasFromPath`, `resolveProjectPath`), `useCanvasSessionStore`, `src-tauri/src/canvas_persistence.rs` (`save_canvas_atomic`, `replace_canvas_file`) | The frontend normalizes paths and serializes a JSON session. A session queue orders persistence requests. Rust checks the destination and replaces it via a temporary sibling file. Recoverable I/O failures must preserve the original bytes. Reuse the atomic replacement pattern and build a read-only legacy importer. |
| External integrations · export implemented, ComfyUI proposed | `useVideoExportStore`, `configure_tauri_builder`, `export_video_blocking` | Export owns FFmpeg subprocesses, progress and destination validation. Retain existing export in Tauri and qualify native export after playback. The former README described ComfyUI, with no current implementation found under `src/` or `src-tauri/src/`. |
| Verification · implemented | `src/bench/`, `e2e/`, `desktop-tests/`, `src-tauri/tests/`, `scripts/media/`, `fixtures/`, `.github/workflows/` | Vitest checks state/math and benchmarks. Playwright covers browser interaction. Desktop WebDriver exercises the Tauri boundary. Corpus tests aggregate runtime, correctness, and performance diagnostics. Keep the commands as legacy qualification gates and add native workload fixtures before comparing runtimes. |

## Native workspace

`native/core` has no GPUI types and depends only on `serde`, `serde_json` and, for three system calls, `libc`. `native/src` turns its state into pixels and input into calls.

| Module | Owns |
| --- | --- |
| `core/src/discovery.rs` | Traversal, limits, batching, backpressure, cancellation and reader threads |
| `core/src/identity.rs` | Locators, file keys, logical assets, file revisions and reconciliation |
| `core/src/live.rs` | Collecting what a system reports about files, and looking at just those |
| `core/src/geometry.rs` | Points, rectangles and the camera |
| `core/src/scene.rs` | Objects, paint order, selection, the linear visibility query and hit testing |
| `core/src/layout.rs` | The slot each arriving object gets |
| `core/src/canvas.rs` | Navigation, selection and direct manipulation as one gesture state |
| `core/src/previews.rs` | Which previews to load, in what order and resolution, and which to keep |
| `core/src/cache.rs` | Previews on disk: format, checks, limits and cleanup |
| `core/src/media.rs` | The errors, limits and types that all crates for pictures and videos share |
| `media/src/` | Reading, checking and decoding image files with ImageIO, and the pictures embedded in HEIC and RAW files |
| `core/src/raw.rs`, `core/src/tiff.rs` | Finding the JPEG previews in RAW files and describing such files, in small bounded reads, for both media crates |
| `media-linux/src/` | The same interface for JPEG, PNG and the previews in RAW files on Linux |
| `video-linux/src/` | The same for videos on Linux, with the FFmpeg of the system: still frames, details and a player |
| `matroska/src/` | Reader for MKV files, without any platform |
| `video/src/` | Reading video files, still frames, and a player that knows nothing about GPUI |
| `video/playback/` | An experiment that plays videos in a GPUI window. It is not part of the app. |
| `core/src/density.rs` | What to draw individually and what to merge at a given zoom |
| `core/src/workspace.rs` | Applying batches to the catalog and scene, rejecting stale ones, and turning the contents into a document and back |
| `core/src/history.rs` | Undo and redo, and naming the contents to tell whether they are saved |
| `core/src/document.rs` | The file format: reading, checking and writing it |
| `core/src/store.rs` | Reading and atomically replacing workspace files |
| `core/src/survey.rs` | What became of the files that a saved workspace knows |
| `core/src/evidence.rs` | What tells the files that a workspace knows from others with the same names |
| `core/src/recovery.rs` | Copies of unsaved work for the time after a crash |
| `core/src/legacy.rs` | Reading canvases of the Tauri app |
| `src/desktop.rs` | Application start, actions, key bindings, menus and the window |
| `src/view.rs` | The window's state: ingestion timer, previews, toolbar and status |
| `src/files.rs` | Opening, saving, leaving and recovering workspaces, and their questions |
| `src/canvas.rs` | Painting the canvas and routing pointer input to the core |
| `src/theme.rs` | Colors for light and dark appearance |
| `src/workload.rs`, `src/browse.rs`, `src/reopen.rs` | Frame, preview and reopening measurements, compiled only with the `workloads` feature |
| `src/events.rs`, `src/live.rs` | Asking Linux about changes in folders (inotify), and bringing them into the window |
| `src/loader.rs` | Running preview jobs, limits, and turning pixels into GPUI images |
| `src/pictures.rs` | Choosing the crate that reads a file |
| `src/find.rs` | Finding files by name |
| `src/platform.rs` | What differs between macOS and Linux: folders, shortcuts and panels |
| `src/playback.rs`, `src/surface.rs` | Playing the selected video, and what a frame of it is for GPUI on each system |
| `src/trace.rs` | Opt-in main-thread timing for qualification runs |

```mermaid
flowchart LR
  root["Argument or folder picker"] --> slot["Latest request"]
  slot --> readers["At most 2 reader threads"]
  readers -->|"queue of 4 batches"| tick["16 ms UI tick"]
  tick --> workspace["Catalog and scene"]
  workspace --> plan["Frame plan: what is on screen"]
  plan --> viewport["GPUI canvas"]
  plan -->|"demand, every frame"| previews["Preview scheduler"]
  previews -->|"at most 6 wanted jobs"| media["Preview cache, ImageIO and VideoToolbox on system threads"]
  media -->|"size, pixels, fingerprint"| previews
  previews -->|"at most 8 MiB of new textures per frame"| viewport
```

### Discovery

`Discovery` owns at most one active traversal. `start` cancels the previous one and returns a `Generation`; `poll` never blocks.

| Concern | Behavior |
| --- | --- |
| Limits | The app reads at most 100,000 entries and 16 levels below the root. Every entry counts, including folders, links and errors, so the limit also bounds the folders waiting to be visited. |
| Batches | At most 256 observations, or whatever is ready at the first entry after 50 ms. Each batch carries running totals, and the last carries the outcome. |
| Backpressure | Four batches may wait. The reader then blocks until the UI takes one, or until its receiver is dropped. |
| Threads | At most two readers exist per window. If both are stuck, one request waits and a newer one replaces it. A panic ends its traversal as interrupted, and the thread returns to the pool. |
| Order | Breadth first, one folder open at a time. Batches are sorted internally; order across batches follows the filesystem. |
| Symlinks | Counted and never followed, whether they point to files or folders. A root that is itself a link is rejected with a reason. |
| Errors | An unreadable folder or entry is counted, the first one is named, and traversal continues. An unusable root ends the traversal with a reason. |
| Writes | None. Discovery only lists directories and reads metadata. |

**Stale results.** The queue belongs to the active traversal, so replacing it discards every undelivered batch. `Workspace::apply` also rejects a batch from any other generation, or one that arrives after the end.

**Cancellation limits.** Cancellation is checked between entries and while the queue is full. It cannot interrupt a system call. A `readdir` or `lstat` blocked on an unreachable network volume keeps its reader thread until the kernel returns. The UI, window close and quit never wait for it, but two such calls hold back later folders, and the footer stays at zero files meanwhile. Up to 255 files already found can also wait behind a stalled call, because age is checked only when an entry arrives.

**Remaining race.** Discovery checks that a folder is not a link and then opens it by path. Something that swaps the folder for a link between those calls can redirect that one read. Preview decoding has the same gap: it reopens the file by path and refuses a link only in the last component, so a swapped parent folder can redirect it. Both only read. Closing the gap needs descriptor-relative access. Discovery is not a sandbox.

### Identity

| Identity | Type | Meaning and lifetime |
| --- | --- | --- |
| Logical asset | `AssetId` | One per locator. Never reused within a catalog, including after another folder opens. |
| Spatial object | `ObjectId` | One placement on the canvas. Several can refer to one asset. Never reused within a scene. |
| Locator | `Locator` | The native path as observed. Never canonicalized, case-folded or converted to UTF-8. Text for display is a separate, lossy conversion. |
| Platform file | `Option<FileKey>` | Device and inode on Unix, otherwise absent. Evidence only: numbers can be reused, and some network filesystems invent them. |
| File revision | `Fingerprint` | Volume, file number, size, modification and change time. Previews carry the one they were read from. |

The locator decides identity. A shared file key is reported and never merges assets.

| Observation | Result |
| --- | --- |
| Same locator again, with or without a key | Same asset, nothing added |
| Same locator, different file key | Same asset, reported as replaced |
| New locator, known file key (hard link or rename) | New asset that names the earliest match |
| Names that differ only by case | Separate locators. A case-insensitive volume lists one of them; two spellings of one file share a key. |
| Non-UTF-8 names | Separate locators even when they display identically. Tested end to end on Linux, since macOS volumes reject such names. |
| Rename known to the caller | `Catalog::relocate` keeps the asset and refuses a locator that another asset owns |

A scan cannot tell a rename from a hard link, because the old name may still exist. Opening a saved workspace supplies that evidence, as [described below](#finding-the-files-again).

### Workspace integration

Opening a folder replaces the scene and catalog, resets the camera and selection, ends any gesture, and releases the previous previews from GPUI's atlas. While a folder is being read, new objects are only appended: camera, selection, positions and object IDs do not change.

The view polls every 16 ms while a traversal is active and takes at most one queue (1,024 files) per tick. This bounds the work added to a frame and limits ingestion to about 60,000 files per second. A stalled traversal costs an empty poll per tick. Paths are hashed on the reader thread; hashing them on the UI thread caused an 18 ms stall when the catalog grew.

### Watching folders

On Linux, files that other programs add, change, rename or delete show up while the folder is open. Selection, camera, a gesture and the undo history stay as they are, and the workspace does not count as edited. macOS has no watcher yet: there, files are checked when the window becomes active and with **Look for Files Again**.

**What the system reports is only a hint.** It can come late, more than once, for a file that is still being written, or not at all. So every name that was reported is looked at in the way a survey does it.

1. One inotify queue per folder, without a thread of its own, watches each folder right before it is read. The window asks it every 250 ms.
2. `Hints` collects names until nothing was reported about them for half a second, but for 2 s at most. What changes again and again is looked at after 1, 2, 4, 8 and then every 16 s. Beyond 4,096 names their folders are looked at, beyond 256 folders everything.
3. `live::look` runs on a background thread. The window takes over at most 1,024 results at a time.

| Case | Behavior |
| --- | --- |
| The queue overflows, a disk goes, or the root or a folder around it moves | Everything is looked at |
| A new file is still being written | It waits until it is calm, for about 31 s at most, and then gets a tile |
| A file has several hard links | All its known names are looked at, because the system reports only the one that was used |
| Known files are outside of the root | Each is watched by its name. Nothing else in their folders matters. |
| More than 8,192 folders, or some that may not be watched | The status bar counts them |
| Network, FUSE and shared volumes | The status bar says that changes may go unnoticed. Other computers do not cause reports. |
| Workspaces, unfinished saves and stored previews | They never get a tile |

**Another disk.** While folders are watched, [evidence](#finding-the-files-again) is only needed where another disk can have come. A watched folder has a number that the kernel never gives to another one, and `Workspace` remembers those in which known files were found and accepted. An empty card proves nothing: what is copied to it later can have the same names. A folder is on the same disk if its number is known, or if one around it, up to the root, is and no other disk is mounted between. Elsewhere the files are judged with their disk. The numbers are asked for before files are read and after.

So photos that are deleted and written anew inside of the opened folder are edits. If the opened folder itself was made anew, they are held, because it could as well contain the photos of the next card. Numbers prove nothing on network and FUSE volumes, so these are judged at every look at everything.

A look while the window is open never asks and never accepts doubtful files. A watcher hint alone supplies no volume identity. If a changed file or a proposed rename points to a different file when rechecked, the pass keeps the saved association and withholds the preview until a later look can resolve it. Files that are held say so on their tiles, the status bar names **Ctrl+R**, and that asks. While that question is on screen, nothing is looked at.

**Not noticed at once:** a file that is kept open after it was written, a disk that is mounted over a folder, and folders outside of the root that are deleted and made again or move together with one further up. Returning to the window finds these if a file is missing, and **Look for Files Again** always does.

## Spatial engine (VM-02)

### Coordinates

| Space | Unit | Used for |
| --- | --- | --- |
| World | `f64`, 1 unit is 1 point at 100% zoom | Object bounds, layout, gesture anchors |
| Screen | `f64` points from the canvas's top left corner | Pointer input, handles, captions, thresholds |
| Window | GPUI `Pixels`, screen plus the canvas origin | Painting |

`Camera` is the only conversion between world and screen. An object's box is its image: both scale by the zoom and nothing else. Captions, borders and handles have a constant screen size and never take space from the image. This replaces the VM-00 tile, whose image height was a world length minus a screen constant, so images changed proportions while zooming.

An object starts as a 160-unit square. When the size of its image is known, it shrinks to that aspect ratio around the center of its box, keeping its longest side. This also works while the object is being moved or resized.

### Invariants

- Zooming at a point keeps the world position under it. Zoom stays between 1/512 and 16. A camera change with a result that is not finite is ignored.
- Objects never move unless the user moves them. A slot depends only on arrival order.
- Paint order is insertion order, then objects brought to the front by a move. Hit testing uses the same order, so a press takes what is visibly on top.
- Selection holds sorted, unique IDs.
- One pointer gesture exists at a time. Its anchors are world positions, so scrolling or zooming during a drag keeps the grabbed point under the pointer.

### Gestures

| Event during a gesture | Result |
| --- | --- |
| Button released, or found to be up already | Keeps what is on screen |
| Window loses focus | Same as a release |
| **Escape** | Restores bounds, paint order and selection from before the press |
| Another folder opens | The gesture ends with its scene |
| Files or image sizes arrive | The gesture continues |

Gestures follow the shipped Tauri app: dragging the background selects, two-finger scrolling pans, and a pinch or **Cmd**+scroll zooms. A wheel with notches zooms, because it cannot pan in two directions. The VM-01 prototype panned on a background drag. Panning by drag is now on the space bar and the middle and right buttons.

### Layout

Objects fill pages of 8 × 6 slots, and pages fill a square that grows in rings. Existing objects keep their place when more arrive, and 100,000 files form a roughly square field instead of a strip 20,000 rows long. The order is that of arrival: files are sorted by path within a batch, and a batch ends after 256 files or 50 ms. Two scans of the same folder can therefore place files differently. Sorting is a view option for a later phase.

### Drawing

`density::Plan` turns the scene into a frame. Objects above a minimum screen size are drawn one by one, and the rest are merged into 4-point coverage cells. The minimum starts at 4 points and doubles up to 32 until at most 12,000 objects remain. If that is not enough, the topmost ones win. Coverage cells are anchored in the world, so they do not flicker while panning. Coverage is painted below everything else. A small object on top of a much larger one therefore disappears when zoomed far out, unless it is selected.

The canvas is one custom GPUI element that paints quads, images and text directly. The first version used one GPUI element per object. With 11,088 objects on screen it needed 18.1 ms per frame against 3.5 ms for direct painting.

### Frame pipeline

This describes GPUI 0.3.0 on macOS, read from the pinned source.

| Stage | Where | Measured by |
| --- | --- | --- |
| Input delivery | AppKit calls `Window::dispatch_event` on the main thread | Not measured. Hardware and WindowServer delay is invisible to the app. |
| State update | The handler changes the core at once. Redraw requests before the next frame merge. | Part of `dirty_at` to draw |
| Layout and paint | On a display link tick, `Window::draw` runs request-layout, prepaint and paint | Workload runner, `plan` and `paint` in diagnostics |
| Submission | `MetalRenderer::draw` waits for a drawable, encodes, commits and returns | Workload runner |
| GPU execution | Metal | Instruments only. GPUI does not expose it. |
| Presentation | WindowServer | Instruments only |

GPUI does not coalesce input itself, but draws at most once per display tick. The renderer keeps three drawables, so a frame reaches the screen about 32 ms after its CPU work. Shortening that queue needs a GPUI fork.

First-time images are uploaded inside `paint_image` on the main thread. A thousand new images in one frame took 64 ms, which is why the [image system](#image-system-vm-03) limits uploads per frame.

**Diagnostics.** **Shift+Cmd+D** shows object counts and plan and paint time in the status bar. The `workloads` feature adds the runner described in [Benchmarks](BENCHMARKS.md#vm-02-spatial-engine) and is absent from normal builds.

### Decisions

| Decision | Reason |
| --- | --- |
| Keep the linear visibility scan | It takes 0.07–0.16 ms at 100,000 objects. A grid saved at most 0.07 ms of an 8.3 ms frame and was about ten times slower when objects overlap. The grid remains in the `baseline` example. |
| One custom element | Five times faster than an element per object at the drawing budget |
| Resize is always uniform | Media keeps its proportions. Cropping is a separate feature. |
| Release keeps, Escape restores | An interrupted drag should not lose work |

## Image system (VM-03)

### Flow

1. Every frame, the view turns the frame plan into demand: each visible image with its size in physical pixels, its distance from the center and whether it is selected. When nothing on screen is missing, the 256 nearest images around the screen are added, unless they are too small to show.
2. `Previews::want` replaces the previous demand, picks a resolution for each image and cancels jobs that no longer matter.
3. `Previews::dispatch` hands out jobs while the limits allow. A job reads stored previews, the size of an image or its pixels. Up to 32 cheap jobs share a thread, because results arrive once per frame. Their number follows the time they take, so slow files get a thread each, and a batch that hangs gives back the rest after 100 ms.
4. `Previews::complete` checks a result against the open folder and the file's fingerprint, stores it and releases what no longer fits.
5. `Previews::paint` picks the best preview for each object. The object shows a placeholder with its file type, or the reason for a failure, until there is one.

There is no stored queue. The next jobs are ranked from the current demand, so scrolling past a thousand images leaves nothing behind.

### Order of work

| Class | Work |
| --- | --- |
| 1 | Sizes of visible images, so that they get their proportions |
| 2 | First previews: selected, then nearest to the center |
| 3 | Sharper previews: selected, then nearest |
| 4 | Checking files for changes |
| 5 | Images around the screen |

Within each class, reading the cache comes before decoding. Every eighth job goes to whatever has waited longest. A decoder that needs more memory than is free waits for it, and smaller jobs do not overtake it. The exception is when a running job has not returned for three seconds, for example because a network volume does not answer. Then whatever fits may pass, so one stuck file does not stop the rest.

### Resolution

Previews have a longest side of 16, 32, 64, 128, 256, 512, 1,024, 2,048 or 4,096 pixels. An image gets the smallest tier that covers its size on screen. While a sharper one loads, the previous one stays. Both stay in memory afterwards as long as there is room, so zooming back and forth does not load anything again. Pictures appear from 8 physical pixels on, and smaller objects are plain tiles. Beyond 4,096 pixels an image is magnified. Tiles for deep zoom are not implemented.

If everything on screen does not fit into memory, all visible images use a lower tier. Raising it again needs a quarter of the budget to spare, which prevents loading and dropping in turns.

### Limits

| Limit | Value | Enforced by |
| --- | ---: | --- |
| Preview pixels held | 256 MiB | Eviction: off screen first, oldest first, then redundant tiers |
| Estimated memory of running decoders | 256 MiB, or one larger job alone | Dispatch |
| Jobs with wanted results | 6 | Dispatch |
| Jobs in total, with cancelled ones that have not returned | 12 | Dispatch |
| Reading a whole file over 4 MiB to find its size | One at a time, up to 256 MiB, outside the estimate above. Smaller ones add at most 48 MiB. | Media crate |
| New textures per frame | 8 MiB, or one larger preview | `paint`, which falls back to a preview the GPU has |
| Encoded file, source pixels | 256 MiB, 128 megapixels | Media crate |

GPUI keeps the pixels of each image in memory after uploading them, so a visible preview takes its size twice. GPUI also keeps up to 64 MiB of textures that left the screen. These limits describe pixels and estimates. They are not the footprint of the process, which [Benchmarks](BENCHMARKS.md#memory) reports.

### File revisions

A preview belongs to the fingerprint of the file it was read from. The media crate compares the fingerprint before and after reading and discards the result if it changed.

- When the window becomes active again, with **Look for Files Again**, or [while it stays open on Linux](#watching-folders), files on screen are checked. A changed file keeps its old preview until the new one is ready.
- An object whose image changed its proportions keeps its center and its longest side.
- Each turn of a photo has previews of its own. What a read finds out about the file reaches all of them, so they never show two versions of it.
- Jobs overlap, and fingerprints do not say which came first. A result that disagrees with what is known replaces it only if its job began after everything known had been learned. Otherwise nothing changes, and a job that begins later decides. Failures count for the file and not for each turn.
- **A file that keeps changing rests.** After twelve results that disagree within one check, or three attempts at a file that is being written, no job begins for it for half a second. The rest then doubles, up to 16 seconds. This goes on for as long as the file is changing, so a file that something writes to all the time costs little, and one that is finished appears by itself.
- **A file that is missing after that** is final after three looks that miss it. If looks find it and still settle nothing, for example because its contents cannot be read, three more follow at most. A photo on a failing disk is not read again and again.
- `recheck` has every file checked, `recheck_files` only the named ones. `Previews::wakes_at` names the end of the first rest, and the view has one timer for it.
- What is painted comes from `WorkspaceView::picture`, which has nothing for an absent file.
- A result for a closed folder is dropped. A cancelled job's result is kept only if it matches the current fingerprint.
- On macOS, changes are not noticed while the window stays active.

### Failures

| Failure | Behavior |
| --- | --- |
| Unsupported, damaged, too large, decoder panic | Named on the placeholder, and a preview of the previous content is dropped. Tried again after the window was inactive, or once a change of the file was noticed. |
| Unavailable, or changing while it is read | Three attempts in total, then named. A previous preview stays. |
| Cancelled | Not a failure |

ImageIO fills in the missing part of a truncated file without reporting it, so the media crate checks the file structure itself. It detects missing data, not altered data.

A panic is caught and becomes a failure of that file. A crash or endless loop inside ImageIO is not contained. That needs a separate process. Six visible files on a volume that does not answer occupy all six jobs until the user scrolls away from them, and twelve occupy every thread.

**Memory of decoders on Linux.** glibc learns from the first large blocks to keep them, and does so for each thread: 1.9 GiB stayed after the still frames of 79 films in 4K. So the app has blocks from 1 MiB on go back to the system when they are freed, except while a film is open (`video-linux/src/memory.rs`). Then too, no thread keeps more than about 18 MiB at the end of its heap. This concerns only its own process, where it takes precedence over `GLIBC_TUNABLES`. With a limit of 128 KiB, the longest draw rose from 3 to 7 ms, which is why smaller blocks stay as they were.

### Formats

On macOS: JPEG, PNG, TIFF, HEIC and HEIF, AVIF, GIF (first frame), WebP and BMP. On Linux: JPEG and PNG. Orientation is applied and colors are converted to sRGB, which clips wide-gamut images.

- **HEIC** previews up to 256 pixels come from the embedded thumbnail. It must belong to the main image, lie completely inside the file, and have the same proportions, rotation and color profile. Cropped and transparent images are decoded in full. Otherwise the image is decoded. An editor that changes the picture but keeps the old thumbnail would go unnoticed at these sizes.
- **RAW** files (ARW and DNG) show the largest embedded JPEG with the proportions of the photo. They are not developed. If there are several, the information panel describes the largest and says so, because a small view can show another one. On Linux, DNG is tested with generated files only. Such a preview is its own upper limit: 1,616 pixels in the qualified ARW files and 1,024 in the DNG files. An ICC profile inside the preview says what its colors mean, even if it cannot be used, which means sRGB. Without one, the camera's **Adobe RGB** flag decides. The information panel follows the same rule. A file without one says **no preview**. Other RAW formats, such as RAF, are not read.
- **Videos** (MP4, MOV, M4V and MKV, on Linux also WebM) show a frame and a ▶ badge. See [Video](#video-vm-05).

### Decisions

| Decision | Reason |
| --- | --- |
| ImageIO instead of the `image` crate | JPEG is 1.2 to 3.9 times faster and previews up to 512 pixels need far less memory. It also reads HEIC. PNG is up to 1.3 times slower. |
| Rank from demand instead of a priority queue with generations, as the Tauri app has | Obsolete requests cannot pile up, and there is one place that decides |
| Six jobs | Eight were faster for a full overview, but leave little for the main thread and other apps |
| A separate media crate | The unsafe ImageIO calls stay in one small place that is tested without a window |

### Preview cache

Small previews are stored in `~/Library/Caches/com.asynthetic.visual-manager.native/previews`, or below `XDG_CACHE_HOME` on Linux. Deleting the folder is safe at any time.

- **Contents.** One file per source with its size and previews of 16 to 128 pixels, and one file for each preview of 256 or 512 pixels. Larger ones are not stored.
- **Validity.** An entry counts only if the file key, size, modification and change time equal those read in this session, and its checksum matches. FAT and exFAT record no change time of their own, so there the first and last 64 KiB of the file are compared as well. `REPRESENTATION` in `loader.rs` has to be raised whenever the same file would give other pixels. A file that changed less than three seconds before it was read is not stored, because a second change could leave the same time.
- **Limits.** 1 GiB, of which larger previews may use half. The longest unused entries go first. About 16 MiB may wait to be written, and more is dropped.
- **Safety.** Entries are written to a temporary file and renamed. They are not synced, because a torn entry fails its checksum. Only files with the cache's own names are ever deleted. A cache that cannot be used is not an error.
- **Free space.** With less than 2 GiB free on its disk, the cache stores nothing and gives entries back, once a minute, until there is enough again. A full disk costs only entries.
- **Size.** `VISUAL_MANAGER_CACHE_MIB` replaces the 1 GiB, and `0` turns the cache off.
- **Privacy.** Previews and the full paths of their sources are stored unencrypted, readable only by the user, and outlive a deleted source until they are evicted. **File → Clear Preview Cache**, or `--clear-preview-cache` without a window, removes all of them and nothing else in that folder.
- A folder of more than about 10,000 to 20,000 files does not fit, and reading all of it pushes out its own entries.

One file per source was faster than one per preview (298 against 1,144 ms to write 5,500). A single pack file saved about 30 ms of reading and would need compaction and locking.

## Video (VM-05)

`native/video` reads MP4 and MOV with AVFoundation, and MKV with the small bounded reader in `native/matroska`, and decodes with VideoToolbox. The reader depends on no platform, so it is tested on Linux, too. FFmpeg is not used on macOS: it is not on every machine, and one process per seek is slow.

**In the app**, a video is a picture like any other. It goes through the same scheduler, limits and cache. It is the first keyframe from a tenth into the film on that is not black or blank.

**Playback** in the app is for one selected video, silent and in SDR. Selecting it opens nothing: the first command does. `core/src/playback.rs` decides what should happen and knows no decoder. `src/playback.rs` compares that with the selection, the screen and the player in every frame, and gives the player its orders. `native/video/playback` remains an experiment that measures the player outside of the app.

| What happens | Playback |
| --- | --- |
| Another selection, none or several; the object is removed; other contents; the window closes | Stops at once. The poster comes back. |
| The file changes, disappears or cannot be decoded | Stops and says why. Playing again opens it anew. |
| The object leaves the screen, or the window is covered or minimized | Pauses, and stops after 10 seconds. The next play continues there. |
| Another window becomes active | Goes on. GPUI draws at most 30 frames per second then. |
| The end | Stays on the last frame. Playing again starts over. |

- **Seeking.** One target at a time is on its way to the decoder. Of those that follow meanwhile, only the latest is kept. A drag along the track holds playback, and **Escape** goes back to where it began.
- **Budget.** It is separate from that of the previews, because a player cannot give up single frames. Its surfaces have the size of the object on screen, in steps of 480, 960, 1,920 and 3,840 pixels, and at most 10 are in use: 119 MiB in 4K. With the decoder, playing 4K took about 160 MiB. [Linux](#playback-on-linux) has other limits. When the zoom has settled, the player changes the size without opening the file again.
- **Closing** never waits. The thread of a closed player ends on its own and counts until then. One player may be open while another closes, and a third waits.
- **Paint order.** On macOS, GPUI draws a surface in its place among overlapping quads and images, but above everything in the same `paint_layer`. The app paints it outside of layers. A surface has no opacity, rounded corners or rotation, so the player turns the frames.
- **Leftovers.** GPUI's texture cache on macOS keeps the last frames of a closed video until another surface is drawn. The app draws one of a single point, hidden below the background, 1.2 seconds later.

These limits remain. All but the first and the last are about macOS:

- **Sound** and its clock are missing.
- **Color.** `paint_surface` in GPUI 0.3.0 assumes 8 bits, full range and BT.601. Every frame is converted to that first, so the path is not free of copies. HDR is shown as SDR, and the status bar says so. Correct HDR needs a native layer.
- **Old color standards.** Videos tagged as PAL or NTSC have slightly different saturated colors in the player than in their still frame, which is right. Small videos without a tag are taken for BT.709 in both, while QuickTime assumes NTSC.
- **Rare streams.** A stream that reorders more than four frames loses some of them. After the system has invalidated a decoder, for example, playback stops as if the file were damaged, and playing again opens it anew.
- **Unfinished recordings** without a duration play, but have no track to drag along.

On macOS, images are no alternative to surfaces: they took 23 to 38% of the main thread, against 3%.

### What sound, HDR and tiles would take

Findings from reading GPUI 0.3.0 and Apple's interfaces, and from the measurements in [Campaign III-A](CAMPAIGN-III-MACOS.md#findings-for-later-work). None of this is built.

- **Sound.** An `AVSampleBufferRenderSynchronizer` with an `AVSampleBufferAudioRenderer` would own the clock, and `Player::position` would read its time instead of counting from `Instant`. The rest of the player stays: frames are already picked by a position. A second reader delivers the audio of MP4 and MOV. MKV needs its audio packets from `native/matroska`, which skips them now, and a format description for AAC, Opus or FLAC. Open questions are the latency of Bluetooth devices, a device that changes while playing, and one sound at a time.
- **HDR.** GPUI's window is one `CAMetalLayer` with 8 bits per channel in Display P3, and its surface shader accepts one 8-bit format. Values above white cannot pass through it. Correct HDR needs a layer of its own in the window, such as an `AVSampleBufferDisplayLayer`, placed by the camera in every frame. It would lie above or below everything that GPUI draws, so the bar, marks and overlapping objects need another arrangement. SDR in more colors than sRGB needs the same.
- **Tiles.** See [the measurement](CAMPAIGN-III-MACOS.md#deep-zoom).

### Still frames on Linux

`native/video-linux` has the same interface as `native/video`. A small C shim is compiled against the FFmpeg headers, and opens the libraries of the system (6.1 or later) with `dlopen` at the first video. They are optional: without them, videos have no pictures and do not play, one line on stderr names the missing library, and everything else works. A build fits the major versions that it was made for. A bundle must never contain a GPL build of FFmpeg.

- **What is shown:** H.264, HEVC, AV1, VP9, VP8 and ProRes, as far as that FFmpeg has the decoder. It is the first good keyframe at 10, 25, 40, 60 or 0 percent of the film, else a frame of a short run from the start. The colors follow the same curve as on macOS. HDR videos (PQ and HLG) have no picture yet.
- **Reading:** Rust does all of it, at most 64 MiB for a probe and 128 MiB for a poster; a usual film takes 1 to 2 MiB. FFmpeg cannot open another file. Decoding uses one thread and the processor.
- **Hostile files:** FFmpeg makes an index of every track before it says what is in a file, and searches it in quadratic time. `outline.rs` therefore walks the headers first and leaves only known boxes of the one track that is shown. A new kind of box that a poster needs has to be added there. Long searches are not begun.
- **A film that is black at all of these places** shows a black frame.
- **Location** metadata never reaches FFmpeg or the app.
- **A crash inside a decoder ends the app,** and may do so again with the same folder. `VISUAL_MANAGER_VIDEO=off` turns videos off.

### Playback on Linux

The keys, the bar and the rules are those of the table [above](#video-vm-05), and so is the code that follows them. It is silent as well. `video-linux/src/player.rs` has the clock, the generations and the queue of the macOS player, and `reader.rs` goes to any place of a film.

GPUI draws surfaces only on Apple systems. So every frame is a new image, which is copied twice on the main thread and once by the GPU. In 1080p this costs less than a millisecond. The image goes with the first frame of the window that does not show it.

| Limit | Value |
| --- | --- |
| Pixels of a frame on screen | Those of 1,920 × 1,080, whatever the film has. A larger one is scaled down, and looks soft on a larger display or enlarged. |
| Frames ready to show | 4, and 6 images at once: 47 MiB |
| Threads that decode | 8, and fewer above 4K |
| Memory of a player, at most | About 250 MiB for a film in 1080p, 640 MiB in 4K, 1.6 GiB for the largest frames. Memory of the GPU comes on top. |
| Reading | 64 MiB to open a film, 512 MiB for a jump, 256 MiB up to the next frame |

- **Early frames.** A frame is due 8 ms before its time. The times of a video with 60 frames per second lie exactly on the refreshes of a display with 60 Hz, and the smallest jitter would drop one.
- **Changes.** A file that is replaced or edited stops its video within about a second, also during a pause, and the bar says **changed on disk**. So does one of which only the permissions changed, and **K** plays it again. A removed one stops as well, is **missing** and has no bar. A renamed one is found again and plays with the next **K**. Until then, the status bar calls it **changed on disk** or **unavailable**, whichever was noticed first. An MP4 file that is shorter than its index says plays to that place and is **damaged** then.
- **Memory after closing.** While a film is open, glibc keeps freed frames, because a new block for each costs the main thread 2 ms. Closing the player ends that at once, and its thread returns the gaps to the system. Previews may use the gaps again, which then keep their memory until the next film is closed. Opening and closing films 200 times left the process as large as before.
- **Jumps** decode everything from the keyframe before. With a keyframe every 250 frames in 1080p60, that took up to 165 ms for H.264 and 379 ms for HEVC (p95), and a second for HEVC in 4K. In a film without an index, a jump over more than 512 MiB fails.
- **AV1** is decoded by dav1d. Before 1.5.1, it can wait for itself without end if it works on several frames of a damaged film at once. Ubuntu 24.04 has 1.4.1. These versions get one frame at a time, which halved the speed here: 74 frames per second in 4K on 24 threads.
- **HEVC** has a tool for recordings of a screen that lets a frame refer to itself. FFmpeg up to at least 9.1 then waits for itself without end if several threads decode. One damaged byte can turn it on, so `hevc.rs` reads the headers first: a film that has it from the start gets one frame at a time, and later packets with it count as damaged.
- **HDR** (PQ and HLG) has no still frame, so it does not play either.
- **Covered windows.** Under a compositing window manager they are usually not reported, so a video behind another window plays on.
- **A disk that does not answer** keeps the thread of a closed player. After two of them, no other video plays until it answers, and the status bar says so.

## Choosing photos (CUR-01 to CUR-06)

| Command | Keys | Effect |
| --- | --- | --- |
| Flag | **F** | Flags what is selected, or takes the flags away if all of it has one |
| Show only flagged | **Shift+F** | Hides everything else, and again shows everything as before |
| Turn | **R**, **Shift+R** | A quarter turn to the right or left, each object around its own center |
| Arrange as contact sheet | **Cmd+L** | Moves what is selected into rows |
| Copy to contact sheet | **Shift+Cmd+L** | The same with copies, beside everything else |
| Information | **I** | A panel about the selected file |
| Compare | **C** | Two of the selected photos side by side, in place of the canvas |

Nothing of this writes to a photo or next to it. The workspace is the only place that knows about flags and turns.

- **Flags** belong to the file and not to an object, so all copies on the canvas have the same. They follow a file that is found again elsewhere, and stay when its object is removed.
- **The filter** is a way to look. It is not saved, and neither is where it looks: a document keeps the view of everything. Hidden objects cannot be selected, hit or moved, need no previews, and still keep their places from new files. A flag that is taken away hides the object at once.
- **Turns** belong to the object. The bounds change with them, so hit testing, handles and the density plan know nothing about turning. GPUI cannot draw an image turned, so the pixels are turned once after loading. Until then, the smallest preview that is there is turned on the main thread, which costs at most 1 MiB of pixels per frame. The cache on disk keeps the upright picture only.
- **Contact sheets** keep proportions, use the order of the paths, and never cover another object, including hidden ones. A sheet is one step to undo.

### The information panel

It is open or closed for the whole window and never blocks the canvas. It reads in the background, at most two files at a time and each once, and shows a result only if it is still about the selected file. What it says comes from the headers: 256 KiB of most files, or a bounded walk through the directories of a RAW file.

- **What is shown.** For RAW files it says that the picture is the embedded preview, with its real size next to that of the sensor. So a soft picture is not mistaken for a soft photo.
- **Missing values** are left out if a format has none, and named if they could not be read. Loading, unavailable and unsupported files each have their own text.
- **Location** is never shown. The panel only says that the file has one, because it matters before a file is given away.

### Comparing

It takes the place of the canvas until **C** or **Escape**, which bring back the canvas with its view and selection. Two photos are shown, and the arrow keys go through the others on the active side. **Tab** changes the side. Zoom and place are linked, as parts of the picture, so two files of different sizes show the same detail. **Shift+L** separates them.

The photo on the active side is what is selected. So flags, turns and the information panel work as always. **Undo** goes back to the beginning of the comparison and no further, because nobody would see what it does to the canvas. Previews come from the same scheduler with the same limits, and the canvas asks for none meanwhile. It holds up to 1,000 candidates and compares no videos.

### An older version of the app

An app from before flags and turns opens these documents and keeps both when it saves, with these limits:

- It shows turned photos upright, squeezed into the turned bounds.
- Copies that it makes of turned objects lose the turn.
- If a photo was turned before its size was known, it settles the bounds in the wrong proportions.

## Finding and moving around

**Cmd+F** searches the names of all files. Enter and **Shift+Enter** go through the matches, and each is selected and brought into view. The arrow keys select the nearest object in that direction. The field takes typed letters only. It does not support input methods for languages such as Japanese.

## Linux (VM-L01)

The app builds and runs on Linux with the unmodified GPUI 0.3.0. It was [qualified on one NVIDIA GPU with X11](VM-Q2-LINUX.md). It is not a supported platform.

| Part | State |
| --- | --- |
| Core, saving, recovery, file identity | Same code. Tests pass. |
| Images | JPEG and PNG through `native/media-linux`, with color management. ARW and DNG show the [JPEG embedded in them](#formats). HEIC, RAF and the others say **no preview**. |
| Videos | A [still frame](#still-frames-on-linux), details, and [playback without sound](#playback-on-linux) in at most 1080p. No HDR. |
| Changes of files | [Noticed while the window is open](#watching-folders) |
| Folders | `XDG_STATE_HOME` and `XDG_CACHE_HOME`, with the usual defaults |
| Menus and panels | No menu bar. **Ctrl** replaces **Cmd**. Files and folders are opened with separate commands, because the panel cannot offer both. |
| Questions | `src/prompt.rs` draws them. The view that GPUI has for this cut long text off, ignored the keyboard, and let a second **Ctrl+Q** end the app without an answer. |
| File panels | The desktop portal shows them. If it cannot, the app says so, because GPUI reports that like a cancelled panel. |
| Renderer | Vulkan. GPUI also accepts a software renderer without saying so; [how to tell](NATIVE-SMOKE.md#linux). |
| Not verified | Wayland, high-density displays, trackpads, input methods, and any GPU but one |

## Workspace documents (VM-04)

A workspace is one JSON file with the extension `.vmanager`, wherever the user saves it. It refers to media and never contains or changes it.

### Format, version 1

| Field | Content |
| --- | --- |
| `format`, `version` | `"visual-manager-workspace"` and `1`. A newer version is refused with a reason and never overwritten. |
| `id`, `next_key`, `next_slot` | Random identity of the document, the next unused key, and the next layout slot for new files |
| `paths` | `"unix"`. Names the rules that paths follow, so that another system can add its own. |
| `root` | The folder that is shown: absolute, and relative to the document. `scan` says whether new files in it are added. |
| `volumes` | Mount points that held the files, as evidence that a disk is absent |
| `assets` | `id`, `path` (below the root, else absolute), and what identified the file: number, size, modification time. Also its size in pixels once known, `flagged` if it is, and for up to 32 files per disk `content`: `size`, `modified_ns` and `sum`, a sum over the first, middle and last 64 KiB. It says which revision it is about, and counts for no other. A path that is not UTF-8 is `{"bytes": "hex"}`. |
| `objects` | **Every** object from back to front: `id`, `asset`, `x`, `y`, `width`, `height`, `settled`, and `rotation` if it is turned: 90, 180 or 270 degrees clockwise. The bounds are those after turning. |
| `view` | World position in the middle of the window, and zoom |
| `links` | Files that belong together, such as HEIC with MOV or RAW with JPEG, each member with a role. Reserved: nothing creates them yet, and a name alone never will. |

- **Unknown fields** of the document, assets, objects and links are kept and written back, also those inside `root` and `view`. Their order and the spelling of numbers can change.
- **Limits:** 256 MiB, a million records, and 512 MiB of memory for unknown fields, which is estimated before anything is kept. Every number, key and reference is checked before anything is shown. A save and a recovery copy go through the same checks before they replace anything, so what was saved can be opened again.
- **`st_dev` is not stored.** It changes when a disk is connected again.
- **Compatibility:** a reader must refuse a higher `version`. New optional fields do not need one, because older versions keep what they do not know. `flagged`, `rotation` and `content` were added this way. [What an older version does with them](#an-older-version-of-the-app) is described below.

### Rules

| Rule | Reason |
| --- | --- |
| Keys belong to the document and are never reused | Session IDs depend on the order of discovery |
| The view is a center and a zoom | It survives another window size |
| `settled` bounds never change by themselves | Learning the size of an image must not undo a resize |
| New files go to free slots after the survey, sorted by path | They never cover a restored object, and the result does not depend on the disk |
| Finding files, learning sizes and moving the view are not edits | They come back by themselves. Anything else would ask to save after every look at a folder. |
| Removing an object keeps its asset in the document | Otherwise the file would return as new |

### Finding the files again

If the document has moved, its media may have too. The folder relative to the document is compared with the saved one by up to 32 of the files. It is used only on proof: more than half of the files whose size is known have the same size and time there, or the same size, if these are that many different sizes. Cameras use names again, and uncompressed files all have one size, so neither proves anything. Without proof the saved folder stays, its files are missing, and the user can point to them.

A file at a known path is not taken for the saved one just because of its name. The name says where a file is; size, time, file number and contents are evidence of which one it is, and equal contents of a sample are no proof either. All known files on one disk are therefore judged together:

| What was found on a disk | Result |
| --- | --- |
| One file does not fit | A changed file with a lasting file number and matching size can be used if sampled contents agree or are unavailable. |
| At least two do not fit, and they are at least half; or at least two samples have other contents, and no fewer than agree | Another disk is connected there |
| Several do not fit, but most of the others have their old file number | The original disk, on which these were edited |
| Several do not fit, and the numbers are others | A copy, or a partly equal collection. What differs is held, and new files wait. As known files, they would speak for this disk at the next look. |
| A sampled file has other contents | It is held for confirmation, even if its file number still matches. Tools that edit files in place can cause this. |
| Known files are gone, and only a common file fits that every card has | It may be another disk |

FAT and exFAT number their files anew at every mount and round times, so numbers do not count there and a rounded time counts as the same. During an ambiguous scan, matching size and time, a lasting file number with matching size, or a matching content sample can support an individual file. A size change stays unresolved even when its file number and timestamp still match. A watcher report in a continuously observed folder can establish edits there. Files in a copy that lost its times may need confirmation even when other samples identify the collection. A source with identical metadata and matching sampled bytes can still be indistinguishable.

**A held file counts as absent** ("another file"). Its tile keeps place, flag and turn. New files on a disk in doubt are left out. Until the user agrees, nothing that was saved about any known file on that disk changes, whatever else is saved. The window asks once after each look, with **Not Now** first and **Use These Files** or **Add Them** second. Agreeing takes exactly the files that were asked about, is an edit that has to be saved, and cannot be undone. The status bar goes on saying how many files are replaced, left out or not confirmed.

The sums are read in the background after a scan or survey, at most 192 KiB per file, never on a disk in doubt, and never from files that macOS would first have to fetch from iCloud. Neither opening nor saving waits for them.

The folder is then read as usual. Files that did not turn up are looked at one by one. What was found arrives through the discovery queue, so the window stays usable.

| Result | Condition |
| --- | --- |
| Renamed | The old path is gone, and exactly one new file on that volume has the same number, size and modification time. No other missing file may match it. |
| Spelled differently | The volume finds the old name, but the folder lists it in other case or another Unicode form |
| Missing | The disk that held it is there and says that the file is not |
| Disk not connected | A recorded or usual mount point (`/Volumes/…`, `/media/…`) is not a mount point now |
| No permission, unreadable | Any other error, which says nothing about the file |

An object whose file is absent keeps its place and says why. **Locate Missing File…** points it to another file. If other missing files have the same name and size in the same new folder, the app offers them and changes them only on agreement. Previews are read again when a path or file number has changed.

### Saving

1. Check the destination filesystem. macOS permits local APFS. A macOS FAT32 image allowed two writers with the same starting revision to both report success, so FAT32 and exFAT on macOS allow browsing and workspace opening only. Linux recognizes local ext filesystems, XFS, Btrfs, exFAT and FAT32. Saves to memory-backed tmpfs report uncertain durability and keep recovery. Unsupported or unrecognized destinations, including NFS, SMB and FUSE, fail before publication. The save dialog offers **Save As…** to a local disk. Physical qualification is tracked separately for removable media.
2. Check that the target is a workspace, and the version that was opened or saved last. A file is one if a JSON reader finds our format and a version among its top-level fields, in any order, also if it is damaged further on. An empty file is not: it may be someone else's.
3. Write a temporary file beside it, lock it, give it a time in whole microseconds, and sync it.
4. Give it its name, and sync the folder.
   - **A free name** is taken by a rename that fails if the name is taken (`RENAME_NOREPLACE`, `RENAME_EXCL`), else by a hard link, which does the same. Only where neither exists is a new file created exclusively and filled under its own name. None of them replaces a file that appears meanwhile.
   - **An existing workspace** is replaced under its lock, and only if the name still belongs to the file that was locked and checked. A lock failure stops replacement, including when the filesystem cannot lock that file.

FAT under Linux writes a new name to the disk later than a sync of the file or folder reports. Only there, the replaced file stays open until the new one has been synced once more, and then the whole volume is synced. Without that, every save was lost when the machine stopped. [How this was measured](CAMPAIGN-III-LINUX.md#persistence).

The filesystem check applies to both first saves and replacements. The app can still browse source media and open an existing workspace from a readable volume. Use **Save As…** to publish changes locally.

Running apps take turns through that lock: of several saves that know the same version, one succeeds and the others are told that the file has changed. Other programs do not know about the lock.

An error at any step leaves the previous file as it was. A file that is not a workspace is never replaced, whatever the user agreed to in the panel. A temporary file is published or removed only while its name still leads to what this save has written. If only the last sync fails, or the volume does not support syncing, the app says that a power failure could undo the save.

Saves run on a background thread, one at a time. Each one carries the name of the contents it writes, so later edits still count as unsaved. Closing waits for a save in progress and then decides whether to ask. Closing a second time offers not to wait, in case the disk does not answer. Of several things that would replace the workspace or close the window, only the last one chosen happens. **Don’t Save** holds for the contents on screen and for that choice. If the choice comes to nothing, because the file cannot be opened, the work still counts as unsaved and keeps its copy. Questions appear one after the other, never over a file panel. A minimized window comes back before it asks.

### Recovery

Work is in one of these states: in memory; **copied** to the recovery folder; **published**, so that the file has it; published **with doubt**, because the disk has not confirmed it; or **durable**.

Five seconds after an edit that has no copy yet, the app writes one to its `Recovery` folder, below `~/Library/Application Support/com.asynthetic.visual-manager.native` or `$XDG_STATE_HOME`, never during a gesture. It is readable only by the user. Saving, undoing or discarding the work removes it. If a copy cannot be written, the status bar says so and the app tries again.

**After a save with doubt** a copy is written at once. It stays through undo, closing and quitting, and holds what was saved, never changes that the user refused to save. It goes once later work based on it is safe.

Each running app keeps a lock file open. A second lock lets only one app at a time create or examine these files. A copy whose lock is free belongs to an app that has ended. The next start compares it with its file, field by field and without looking for the media. If the file has all of the work and can be synced, the copy is removed without a question. Otherwise it is offered at a start without a path argument, or with **File → Recover Unsaved Work…**. Comparing takes two seconds at most, and copies that were not compared by then are kept and offered. A recovered workspace counts as edited, and only the user can save it over the original. Copies older than 30 days are removed. Beyond ten, only copies that were compared and still have unsaved work are, oldest first.

The top-level field `recovery` is reserved in copies only: `path`, `revision` and, if the workspace has a field of that name itself, `kept` with its value.

macOS can end the app without asking, for example at logout. GPUI 0.3 cannot delay that, so the app writes a copy and offers it at the next start.

### Undo

A finished gesture is one step. **Escape** leaves none. Moving, resizing, turning, arranging, flagging, duplicating and removing can be undone, up to 1,000 steps or 64 MiB. Looking is not an edit: the filter, a comparison and the information panel change nothing. Pointing an asset to another file cannot. Each step has a name, so undoing back to the saved contents clears the edited marker.

### Known limits

- Another disk with the same names, sizes and times is recognized only by its contents, and only if the workspace was saved after they had been read. Older workspaces take such a disk for the right one. A difference outside the samples is missed.
- A single replaced file counts as an edit. On FAT and exFAT, several files that another program changed lead to a question.
- A program other than this app that writes an existing workspace in the instant between the last check and the rename loses its version.
- Without exclusive renames and hard links, an app that is killed during a first save can leave an empty file or the beginning of one. The empty one has to be deleted by hand.
- On network volumes under Linux, two running apps that save the same workspace at the same instant can overwrite each other. NFS version 4 has no locks for this. On SMB the lock is let go just before the rename, because Linux cannot replace a file in one step there while it is open.
- The saved file keeps its permission bits. Extended attributes, access lists and other hard links are not carried over.
- While a folder is watched, other files that take the names of known ones inside of it count as edits of these. Flags and turns then belong to the new contents.
- If no known file is left in the opened folder when it is opened or **Look for Files Again** runs, photos that come later are held until the user agrees. Nothing tells an emptied folder from another empty one in its place.
- If another card is pulled right after its first known file was read, that one file counts as edited. The other files recognize the right card when it returns.
- Two windows of the app can open one workspace. The second to save is told that the file has changed.
- The Finder opens `.vmanager` files only with the [app bundle](NATIVE-PACKAGING.md), not with a plain build.

## GPUI selection and open questions

The evaluated dependencies are the standalone, Apache-2.0 GPUI 0.3.0 and its macOS backend, with a committed lockfile. The [upstream repository](https://github.com/zed-industries/gpui) documents Metal on Apple, DirectX 11 on Windows, and wgpu-backed Linux/FreeBSD paths. This slice directly selects the macOS backend. The umbrella platform package's Linux accessibility dependency could not resolve against the local offline cache. Linux has since been [built and started](#linux-vm-l01). Windows is untested. The legacy Rust pin remains 1.96.1. GPUI's macro build used unstable `trim_prefix` on that pin and compiled with stable Rust 1.100.1. Runtime Metal shader compilation uses the backend's published `runtime_shaders` feature. The `font-kit` feature is also required: without it the backend selects a no-op text system and draws no text. VM-00 omitted it, so its labels and footer were never visible.

GPUI provides native event dispatch, window lifecycle, drawing and retained elements, text shaping, background tasks, application state updates, and AccessKit hooks. Keyboard navigation, drop targets, roles/announcements, focus, VoiceOver, and release signing remain qualification tasks. Upstream also provides custom drawing, input, drag/drop and image examples.

Keep GPUI for the macOS slice because it provides a native interaction loop with a small application boundary. Keep Tauri as the qualified feature reference and fallback during the transition. GPUI's image and texture facilities do not establish native video throughput. Compare a Metal/CoreVideo shared surface with a bounded CPU upload against identical legacy decode workloads. Require measured pixel ownership, upload/copy cost, seek behavior, clock synchronization, and dropped-frame recovery before selecting an approach. Evaluate a separate platform video surface if GPUI texture handoff or synchronization cannot meet that gate.

### Task lifetime

Dropping the view cancels ingestion and every preview job. App quit does the same. Teardown never waits for a file system call or a decoder that is already running.
