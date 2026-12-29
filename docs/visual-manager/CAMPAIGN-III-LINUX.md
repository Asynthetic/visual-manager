# Campaign III-B: Linux media, live folders, and safer saving

Built and measured on 2026-12-28 and 29 on `qual/campaign-iii-linux`, which starts at `4d37a66` on `main`. Agents did all of it on a physical Linux workstation, with synthetic key presses and clicks. **No person has judged the result yet.** The [checklist](NATIVE-SMOKE.md#over-moonlight) and the **Operator** column below are open.

On Linux the app now shows the previews in ARW and DNG files and a still frame of each video, plays the selected video without sound, and follows changes in the open folder. On both systems, saving, recovery and recognizing the right files are safer. It still never writes to a photo or video.

## Status

| Package | Issues | Implemented | Tests | Reviewed | Real window | Real media | Performance | Operator |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Saving and recovery | #92, #114, #115 | Yes | Unit, killed processes, machines cut off, network volumes | Five rounds | Yes | – | Saving | Open |
| Which disk is it | #93 | Yes | Unit, random disks | Six rounds | Yes | – | Main thread | Open |
| RAW on Linux | #100, #97, #73 | ARW, DNG | Unit, mutated files | Four rounds | Yes | 64 ARW | Yes | Open |
| Videos on Linux | #100, #97 | Still frames and details | Unit, mutated files | Seven rounds | Yes | 2,864 files, 36 of them damaged | Yes | Open |
| Watching folders | #99 | Linux | Unit, real reports | 13 rounds | Yes | – | Yes | Open |
| Playback on Linux | #116 | At most the pixels of 1080p, no sound, no HDR | Unit, mutated files | Four rounds | Yes | 7 films | Yes | Open |
| Matroska reader | – | No change needed | Fuzzing | – | – | – | – | – |
| Memory | #101 | Linux | Unit | Two rounds | Yes | Yes | Yes | – |
| File systems | #94 | – | FAT32, exFAT, ext4, Btrfs, XFS, SMB, NFS | – | – | – | – | Real cards open |
| Moonlight | #95 | – | – | – | – | – | – | Open |
| HEIC on Linux | #100 | No | – | – | – | – | – | [Not now](#not-done) |

macOS: everything shared was compiled and checked for macOS from Linux, and CI ran its tests on macOS 15. Nobody has used it on a Mac.

## Host

CachyOS with Linux 7.4.0, Ryzen 9 7900X, 62 GiB of memory, GeForce RTX 4070 Ti with driver 620.85.02 and Vulkan 1.4.357, Xorg with Openbox at 1920 × 1080 and 59.93 Hz, FFmpeg 9.1. Sunshine was running during all measurements. Whether somebody was connected was not recorded; at the end nobody was. Another program held 8.3 GiB of GPU memory. Nothing of the system was changed.

## What changed for the user

- **RAW files** (ARW, DNG) show the camera's own JPEG, upright, and the panel says how large it is and that the RAW is not developed.
- **Videos** (MP4, MOV, MKV, WebM) show a still frame, and the panel shows length, size, frame rate and codec. The selected one plays without sound, with the keys and the bar of the Mac. FFmpeg of the system reads them. Without it, the app runs and says so.
- **Changes in the open folder** show up within about a second. On network volumes the status bar says that they may not.
- **Another disk with the same file names** is noticed by what its files contain, and the app asks once. Until then nothing that was saved is changed.
- **A save on FAT32** survives a power cut, which it did not before.
- The app says when it cannot protect unsaved work.

## Persistence

[Saving](ARCHITECTURE.md#saving) and [recovery](ARCHITECTURE.md#recovery) describe the contract. A save is **durable** once file and folder were synced, and only then the app says nothing. If the disk does not confirm it, the app says so and keeps a copy.

| | Before | Now |
| --- | --- | --- |
| **FAT32, machine cut off** | The last save was empty in every round, and the replaced file was lost too | 40 cuts, 28,091 saves reported as durable, none lost |
| **exFAT, ext4, Btrfs, machine cut off** | None lost | None lost |
| **App killed at random moments** | Old or new contents | The same: 40 kills in each run on each file system, and 395 on NFS and 394 on SMB without a missing name |
| **SMB: the name during a save** | Free for a moment at each of 300 saves. A file that appeared was overwritten in all of them. | Never free, none overwritten |
| **NFS 4.2: copies of a crashed app** | Never offered | 3 of 3 offered |
| **A first save that is killed, without hard links** | An empty file could stay in the way | An exclusive rename leaves the old state or the whole file. Only where that is missing too can the beginning of a file stay. |
| **A workspace whose `format` comes after 4 KiB of other fields** | **Save As** refused to replace it | Recognized wherever the field is |
| **An unknown field called `recovery`** | Lost in a recovery copy | Kept |
| **A doubtful save** | Its copy could vanish by an undo | The copy stays until later work is safe |

**Killing a process and cutting power are different tests.** For the second, virtual machines lost their memory while they wrote to disk images. No real card, disk or battery took part, and what a drive does with its own cache is unknown.

**File systems** (#94), all on images or private servers inside throwaway machines:

| | FAT32 | exFAT | ext4 | Btrfs | XFS | SMB 3.1.1 | NFS 4.2 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Hard links | No | No | Yes | Yes | Yes | Yes | Yes |
| Exclusive rename | Yes | Yes | Yes | Yes | Yes | Yes | No, a link instead |
| Time of files | 2 s | 10 ms | 1 ns | 1 ns | 1 ns | 100 ns | 1 ns |
| Numbers survive a mount | No | No | Yes | Yes | Yes | Yes | Yes |
| Tests of saving and disks | Pass | Pass | Pass | Pass | Pass at the start | Pass | Saving |
| Killed | Pass | Pass | Pass | Pass | – | Pass | Pass |
| Cut off | Pass | Pass | Pass | Pass | – | – | – |

CI now repeats the saving tests on FAT32 and exFAT images.

**What stays:** two running apps that save the same workspace on a network volume at the same instant can overwrite each other. NFS 4 has no lock for it. Saving at exactly the same moment, one of two was lost in 300 of 499 trials, against 48 of 500 before, when each save took longer. With up to 3 ms between them it was 11 of 500, against 2. This was the price of never leaving the name empty.

## Which disk is it

[The rules](ARCHITECTURE.md#finding-the-files-again) decide by size, time, file number and samples of the contents, for all files of a disk together. Flags, turns and places belong to the logical photo, which keeps them when its file moves and gives them to no other file by its name alone.

- 2,499 random disks: every look gave the same answer when it was repeated, and no original was lost. Before the corrections, 19 answers changed and 16 originals were lost.
- 1,499 further sequences of a reviewer: 0 lost, 539 and 185 before.
- In a real window: the question appeared once, **Not Now** left the workspace file unchanged, and the original came back without a question.

**What it cannot tell:** a disk with the same names, sizes, times and samples. A workspace that was saved before its contents were sampled. A single replaced file, which counts as edited.

## Linux media

| | Preview | Details | From |
| --- | --- | --- | --- |
| JPEG, PNG | Yes | Yes | libjpeg-turbo, `png` |
| ARW, DNG | The largest usable embedded JPEG | Camera, lens, exposure, size of the RAW. That there is a location, never which. | Own reader, bounded to 2 MiB |
| MP4, MOV, MKV, WebM | One frame, the first that shows something | Length, size, frames per second, codec, HDR | FFmpeg of the system |
| H.264, HEVC, AV1, VP9, ProRes and others | What the installed FFmpeg decodes, on the processor | | |
| RAF and other RAW, HEIC | **No preview** | File only | – |

### RAW

All 64 ARW files of one camera model: decoded without an error, the embedded JPEG is byte for byte what ExifTool extracts, and orientation is the same. The preview has 1616 × 1080 pixels. Reading took a median of 615 KiB per file and 6 ms. 444,379 mutated files caused no panic. **No DNG and no RAF was available**, so DNG rests on generated files.

### Videos

2,864 videos of six folders got a still frame, or a reason why not: 36 files are damaged. In a sample of 190, reading the details took a median of 3 to 28 ms, depending on the folder, and the frame 6 to 54 ms, and at most 1.3 MiB were read at the median. Films are not read to their end.

**FFmpeg runs inside the app.** Reviewers made small files that kept it busy for minutes or took gigabytes. The app now looks at the structure of a file first, and hides from FFmpeg what a still frame does not need. 665,000 mutated films caused no crash and took at most 0.54 s, and the known hostile files end within 1.6 s. A fault inside FFmpeg could still end the app. A separate process with limits would contain that, and is the [recommended next step](#next).

### Not done

- **HEIC:** needs libheif with a decoder that distributions ship with different licences, and no file was available to test with. Deferred.
- **Developing RAW data** (#117): deferred. The panel says what is shown.

## Watching folders

[How it works](ARCHITECTURE.md#watching-folders). Reports of the system are only hints: each reported name is looked at again, a full queue leads to a look at everything, and **Ctrl+R** stays. A change is visible about 0.7 s after the last write, with at most 0.8 ms on the main thread for 10,000 files and 1.05 to 1.33 looks for each change. Threads and open files stay the same. [Numbers](BENCHMARKS.md#watching-folders)

The difficult part is another card with the same names that comes and goes during a look. Reviewers and random tests found several such cases, and CI found one more on ext4, which gives the number of a deleted file to the next one. With real mounts, none of 720 looks was wrong afterwards. In a random model of cards that are exchanged in the middle of a look, 1.9% of 104,000 sequences still end with a wrong answer, nearly always for a single file. It was 4.3% before the last corrections. [Known limits](ARCHITECTURE.md#watching-folders).

## Performance

`4d37a66` against the final build, in turn, twelve times each with 100,000 objects at 59.93 Hz:

- **Neither missed a frame** in 17,280 each. The slowest phase, moving everything, went from 4.91 to 4.70 ms at p50 and from 5.40 to 5.24 ms at p99.
- Phases that draw little take 0.05 to 0.10 ms longer at p50, and up to 0.3 ms at p99. That is measurable and inside the limits, which were set before.
- With 10,000 and 1,000 objects, all differences are inside the limits too.
- Flagging or filtering 10,000 photos takes about 1 ms, turning them 5.3 ms (4.8 before) and a contact sheet of them 15.8 ms (14.8 before).
- The first name that needs another font costs one frame of about 43 ms, on `main` as well.

[All numbers](BENCHMARKS.md#campaign-iii-b). The stream to another computer was not measured.

## Playback on Linux

Decided in two steps. First, a harness showed made-up pictures in the real window at 60 per second, with limits that were set before. Only then the player was built.

GPUI draws the surfaces of the system only on Apple computers, so each frame becomes a new image that is copied to the GPU. That needs no change of GPUI.

| 60 seconds each, 60 pictures per second | Work above a still picture, p50 | Draw, p99 | Main thread | GPU memory | Late frames |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1920 × 1080 | 0.87 ms | 0.75 ms | 6.4% | +32 MiB | 0 |
| The same for five minutes | 0.87 ms | 0.78 ms | 6.3% | +32 MiB, level | 0 |
| The same over 100,000 objects | 0.89 ms | 4.62 ms | 27.7%, of which 22.2% for the canvas | +32 MiB | 0 |
| 3840 × 2160 | 5.60 ms | 3.40 ms | 35.2% | +64 MiB | 0 |
| Limits for a yes, and a no | 3, 6 ms | 6, 8 ms | 25%, 40% | 150, 300 MiB | 0.5%, 2% |

So a film is shown with at most the pixels of 1080p. At 4K, the work for each frame is in between. A patched renderer would lower that, but no measured case demands one. [How it works and its limits](ARCHITECTURE.md#playback-on-linux).

**The result** with 13 films, 7 of them real: none stalled or failed. In 1080p no frame was left out, in 1440p and 4K at most 1.2%. First frames appear after 33 to 334 ms. Jumps take 33 to 184 ms at the median, and 267 to 459 ms in AV1 films in 4K. 200 times opening and closing left memory, threads and files as they were. [All numbers](BENCHMARKS.md#playing-videos-on-linux).

**The processor decodes,** also still frames. NVDEC is faster for a single long decode, but needs 0.3 to 0.6 GiB of GPU memory for each film. With six at once it was slower for six of seven films, and in 4K some failed. [Comparison](BENCHMARKS.md#one-frame-by-processor-or-graphics-card).

## Memory

**The app held 9 MiB of pictures and the process 810 MiB** after browsing 745 photos. The rest had been freed, but glibc learns from large blocks to keep them, for each thread. Now blocks from 1 MiB on go back at once, except while a film is open. The most that a thread keeps beside a film is about 18 MiB. That leaves 275 MiB, and still frames of 79 films in 4K peak at 0.6 GiB instead of 2.4. The overview takes 1.6% longer, frames are as fast. [Numbers](BENCHMARKS.md#memory-after-browsing).

Unknown fields of photos that were removed and can be brought back by undo stay in memory. They never reach a file, and were left as they are.

## Matroska

The reader was fuzzed with coverage for 11.7 million inputs, and by a reviewer for 8.5 million more: no crash, no endless loop, and no memory beyond its limits. It was not changed. The fuzzing target is in `native/matroska/fuzz`.

## Real media

Seven folders that the owner of the computer had named, only read, with a cache of its own for the app. Nothing of them is in this repository.

| Folder | Files shown | Size | First overview, nothing in memory | Read | Again, from the app's cache | No preview |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4K game recordings, mostly HEVC | 79 | 45.3 GiB | 6.1 s | 227 MiB | 0.18 s | 0 |
| Photos: JPEG, ARW and videos | 324 | 6.3 GiB | 22.0 s | 2.3 GiB | 0.18 s | 0 |
| Photos: JPEG | 745 | 8.4 GiB | 60.9 s | 8.4 GiB | 0.18 s | 0 |
| Short videos | 1,978 | 0.8 GiB | 24.2 s | 458 MiB | 0.18 s | 1 |
| Dashcam | 728 | 118.6 GiB | 20.9 s | 391 MiB | 0.18 s | 35 |
| Game recordings | 22 | 8.6 GiB | 1.4 s | 73 MiB | 0.19 s | 0 |
| Mixed videos | 18 | 4.7 GiB | 1.1 s | 105 MiB | 0.20 s | 0 |

- **The 35 dashcam files were cut off** before the camera wrote their index, so no player can find their frames. The app says that they have no preview. The other one is damaged.
- A JPEG has to be read whole, a video only in a few places. So the disk decides how long the photos take.
- After the overview, every folder was browsed, rushed through, zoomed, read again and opened 20 times in turn. One frame was missed, by names that need [another font](BENCHMARKS.md#frames-in-a-window).

**No file was changed by the app.** Names, sizes, times and file numbers were recorded before and compared afterwards. In five folders, all 2,697 files are the same. Between the two others, 14 videos were moved during the campaign, and two were added. No command of the campaign did that, and the app has no function that moves files. Contents were not compared byte by byte.

## Independent review

Reviewers who had not written the code tried to break each part, and then the corrections, until a round found nothing important. 40 reports named 145 defects: 8 critical, 47 important and 90 minor. The critical and important ones are fixed. What stays of the minor ones is in the known limits.

| Area | Worst that was found, and is fixed |
| --- | --- |
| Saving | A save on FAT32 was reported as safe and was empty after a power cut. A correction made saving on NFS non-atomic, and the next one refused every second save there. |
| Recovery | An answer that came just too late deleted another copy. |
| Disks | After **Not Now**, new files from the wrong card vouched for it. One small file that all cards share let a card in. |
| Watching | Several times, photos of another card were taken for edits, or edited photos were hidden. Two corrections by the orchestrator were among these: one was taken back, and one hid all changes as long as a folder could be listed but not entered. |
| RAW | A crafted preview needed 200 times the estimated memory. |
| Videos | A file of 7.7 KB took 3.1 GiB. A file of 3.6 KB kept a thread busy for minutes. A correction ended the app for a damaged length. Wrong colors for RGB video. |
| Playback | Jumps in films without whole keyframes showed a frame up to seconds too late. One damaged byte in an HEVC film made FFmpeg 6.1 and 9.1 wait without end. CI found the same in the AV1 decoder of Ubuntu 24.04. A correction left one thread for films in 6K. |
| Memory | Previews that loaded beside a film left up to 760 MiB after it was closed. |
| Previews | A photo could be decoded without end. A change of one file kept others in square tiles. |

**Deliberate:** if the opened folder itself is deleted and made anew while the app is open, as some exports do, its photos are held and the status bar says that **Ctrl+R** asks. The alternative would give the flags of old photos to those of the next card without a word.

## Tests

On the workstation, on `3a56a83` or a tree that differs only in the crate for videos:

| Suite | Passed | Failed |
| --- | ---: | ---: |
| Core, with Rust 1.100.1 and 1.96.1 | 471 | 0 |
| App, with the `workloads` feature | 239 | 0 |
| Videos, with FFmpeg 9.1 and with 6.1.1 as in Ubuntu 24.04 | 123 | 0 |
| Pictures on Linux | 50 | 0 |
| Matroska | 14 | 0 |
| Clippy without warnings, also for the macOS crates; formatting | Yes | |
| Web, unchanged: Biome, Vitest, Playwright | 188 and 29 | 0, with 7 skipped as before |

CI: all six jobs passed on `3a56a83`, among them the tests on macOS and saving on FAT32 and exFAT images.

In a real window with synthetic input, on the final build: opening, selecting, moving, flags, turns, filter, contact sheet, undo, saving with the panel, reopening and recovery after a kill; adding, editing, renaming and deleting files from outside; 200 rounds of playing.

## Issues

None was closed.

| Issue | State |
| --- | --- |
| #92 Durable saves | Implemented, tested, reviewed. Real removable disks open. |
| #93 Another disk with the same names | Implemented, tested, reviewed, seen in a window. Real cards open. |
| #94 File systems | Tested on images and private servers. Real cards, drives and NTFS open. |
| #95 Moonlight | Not started. The [checklist](NATIVE-SMOKE.md#over-moonlight) is ready. |
| #99 Watching folders | Implemented on Linux, tested, reviewed, measured. macOS not started. |
| #100 Linux media | ARW, DNG and videos done. RAF and HEIC open. |
| #101 Memory | Linux: 275 instead of 810 MiB after browsing 745 photos, without slower frames. macOS open. |
| #97 Details | RAW and videos on Linux done |
| #114 Copies after a doubtful save | Implemented, tested, reviewed |
| #115 Compatibility at the edges of the format | Implemented, tested, reviewed |
| #116 Playback on Linux | Implemented for 1080p, tested, reviewed, measured. 4K at full size, sound and HDR open. |
| #117 Developing RAW | Deferred |
| #50, #61, #73, #96 | Not narrowed. Free angles, editing details, and distribution stay open. |

## What is left on macOS

- Use the app on a Mac: open, flag, save, reopen, save on a memory card, recovery after a kill.
- The corrections of saving and disks are shared and tested by CI on macOS only.
- Watching folders with FSEvents. `Watcher` in `core/src/live.rs` is the interface.

## Next

1. The operator's [checklist](NATIVE-SMOKE.md#over-moonlight), with a real card.
2. FFmpeg in a process of its own, with limits for memory and time.
3. Watching folders on macOS.
4. If 4K at full size is wanted: the renderer has to take frames without a copy, which needs a patched GPUI or one that offers it.

## Going back

- **The app:** build an earlier commit. Documents stay readable in both directions. `content`, a new optional field, is kept by older versions and only makes them unable to use it.
- **The code:** revert the merge commit with `git revert -m 1`. Nothing outside of `native/`, `docs/` and `.github/workflows/native-macos.yml` changed.
- **Previews** that were stored are read again once, in either direction.
- **The Tauri app** was not touched.
