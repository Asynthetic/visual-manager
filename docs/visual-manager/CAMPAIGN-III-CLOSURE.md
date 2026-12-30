# Campaign III closure

## Proposed native alpha support

| Platform | Preview scope | Qualification required |
| --- | --- | --- |
| Apple silicon macOS | JPEG, PNG, HEIC, available embedded RAW previews, supported MP4, MOV and MKV video, photographic curation, workspace save and recovery, silent selected-video playback | CI on macOS 15. Campaign III-A ran on Apple M5 with macOS 27.3.1. The closure candidate needs a fresh run on that host. |
| Linux (experimental) | JPEG, PNG, embedded ARW and DNG previews, MP4, MOV, MKV and WebM posters and silent selected-video playback up to 1080p pixel count, Linux folder watching | Inherit the NVIDIA/Xorg evidence from III-B. Run shared fixes against this candidate on majestic if available. Video needs matching FFmpeg library majors and a supported decoder. |
| Other | The existing Tauri application remains available under its existing identity. | Intel Mac, native Windows and Wayland are outside the native preview. |

Save workspaces to local APFS on the Mac or a qualified local Linux filesystem. Built-in APFS supplies the primary Mac save evidence. Physical external APFS needs operator qualification. On macOS, FAT32 and exFAT support browsing and workspace opening, with Save As to local APFS. Network and other unqualified workspace destinations need an enforced local Save As path. Browsing media and reopening existing documents are separate from workspace publication. Use videos from trusted local libraries. FFmpeg is in-process on Linux and can be disabled with `VISUAL_MANAGER_VIDEO=off`.

## Initial release blockers

- On Linux NFS, two cooperating processes can silently overwrite each other's saves. Review the publication path and fail closed on unqualified destinations.
- The Linux watcher model reports incorrect observations during card swaps. Check whether those observations can become durable workspace identity and preserve the saved association when the evidence is uncertain.
- Native versioning and bundle validation need to preserve the prerelease identity. Build and qualify the exact candidate before making the release decision.

## Integration

III-A baseline is `4d37a665a399db3f348a18a5ed54bca0368b29ed`, the merge of [#113](https://github.com/Asynthetic/visual-manager/pull/113). [#118](https://github.com/Asynthetic/visual-manager/pull/118) is the single final integration target. Closure starts at `281ccf3324e6ad4655867de3b8b5a311631db511`. Its tree `468e0aa328d4a6f740017457f6daabfd45dabd7c` also belongs to the green checkpoint `621d18354db6d81c874b8d9ff238df3ef979ac39`. The macOS job at `281ccf3` was cancelled before any steps. Linux, core/Linux filesystems, legacy Test and Build, Playwright and review passed at that head. Changes in closure require their own qualification.

| Focused PR | Head proven to be an ancestor of the integration |
| --- | --- |
| [#123](https://github.com/Asynthetic/visual-manager/pull/123) | `73be9d7f93f71cb2fafb8e411cb1d295149fa89c` |
| [#124](https://github.com/Asynthetic/visual-manager/pull/124) | `5a38d934f6384e8b4e4e0939a92582b4c103a78e` |
| [#125](https://github.com/Asynthetic/visual-manager/pull/125) | `26cfeef580f25fe26d18b97089f1a30f8491391b` |
| [#126](https://github.com/Asynthetic/visual-manager/pull/126) | `877faeefaae14524a690e186ffd4ba085ec6ef71` |
| [#127](https://github.com/Asynthetic/visual-manager/pull/127) | `96613b8742ce0b5eb85043b17bcaa80357195af3` |
| [#128](https://github.com/Asynthetic/visual-manager/pull/128) | `67cfd1618ef289ef075c8a78072b3ab410c525c1` |

These six PRs were closed with ancestry comments. The branches and review histories remain available.

## Correctness and remaining limits

- Workspace publishing checks the filesystem before touching the target and checks the temporary file's actual filesystem before writing the document. First saves and replacements to unqualified destinations are refused. Replacement also requires a lock, including for a confirmed overwrite. The macOS FAT32 image reproduced two reported successes from the same starting revision, so alpha publication on macOS is limited to APFS. Linux retains its qualified FAT sync order and network volumes still require local Save As. See [saving](ARCHITECTURE.md#saving).
- The watcher rechecks the file key of a changed observation and of a proposed rename. A file hint cannot establish the identity of an exchangeable volume. An individual file stays unresolved when its metadata and sampled contents do not support its prior association. If size and time both differ after reopening, a reused file number alone is insufficient evidence. The former heuristic could take a single replacement for an edit and save its new revision under the existing flag, rotation and layout. Copies that lost their times can require confirmation for unsampled files. Matching metadata and sampled bytes remain a limit of the identification method. See [finding files](ARCHITECTURE.md#finding-the-files-again).
- Recovery and legacy document compatibility use the existing v1 format and recovery lifecycle. After a restart, a matching workspace displaces its uncertain recovery copy only when file and directory sync both confirm durability. The [qualification commands](#reproduce) cover interrupted saves, rejected publication, doubtful durability, undo, stale completions, invalid opens, document limits and unknown fields.
- Linux still uses the system FFmpeg built for the library majors installed on the host. III-B tested 6.1.1 and 9.1 separately. Missing or disabled libraries leave browsing available. [Decoder isolation](https://github.com/Asynthetic/visual-manager/issues/129), audio, HDR playback, 4K presentation, macOS watching, full-resolution inspection, RAW development, curated export, and 3D/audio-library expansion remain future work.

## Reproduce

Run the native gates from the repository root on a Mac. Use the toolchains already installed or install the versions named in the commands.

```sh
cargo +1.96.1 test --locked --manifest-path native/core/Cargo.toml
cargo +1.96.1 test --release --locked --manifest-path native/core/Cargo.toml --test publication size_limit -- --ignored
for manifest in native/{core,media,video,video/playback,matroska}/Cargo.toml native/Cargo.toml; do
  cargo +1.100.1 fmt --manifest-path "$manifest" -- --check
  cargo +1.100.1 clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings
  cargo +1.100.1 test --locked --manifest-path "$manifest"
done
cargo +1.100.1 clippy --locked --manifest-path native/Cargo.toml --all-targets --features workloads -- -D warnings
cargo +1.100.1 test --locked --manifest-path native/Cargo.toml --features workloads
cargo +1.100.1 build --locked --release --manifest-path native/Cargo.toml
native/scripts/check-bundle.sh
```

Run `pnpm test`, `pnpm test:e2e`, `pnpm lint`, `pnpm lint:apply` and `pnpm build` on Node 26 with the repository's pnpm version. CI also runs the legacy Rust and package builds. For Linux, use the packages and tests in [Native CI](../../.github/workflows/native-macos.yml). Keep any workload-enabled executable separate from the release bundle. Use the [macOS benchmark workload](BENCHMARKS.md#frames-in-the-real-app), alternating the III-A and closure builds at 1,000 and 100,000 objects. Record display validity, draw phases, actual presentation evidence where available, scheduler activity and ordinary save separately.

## Operator acceptance

**macOS.** Open the locally built package from Finder and confirm it can coexist with Tauri. Open a real photo library, pan and zoom with the trackpad, flag and filter photos, arrange a contact sheet and rotate and compare a pair. Inspect an embedded RAW preview. Play, pause and scrub a short video, then switch selection. Save a disposable workspace locally, quit and reopen it using Finder. When suitable removable APFS media is available, repeat with a disposable workspace there. On FAT32 or exFAT, check that the app can browse files and that saving prompts you to choose an APFS destination. Confirm recovery of a disposable unsaved workspace after quitting from the Dock. Record the tested build, operating system, outcomes and any prompts.

**Linux over Moonlight.** Open the exact candidate through the normal streamed desktop. Repeat the photo, curation, playback, save/reopen and recovery checks on local storage. Add and rename a disposable source file from another application, then confirm the watcher updates the canvas without losing placement or selection. Verify an uncertain replacement waits for confirmation. Record portal behavior and distinguish host frame pacing from stream latency. See [the detailed Moonlight checklist](NATIVE-SMOKE.md#over-moonlight).

## Issue disposition

- [#92](https://github.com/Asynthetic/visual-manager/issues/92), [#114](https://github.com/Asynthetic/visual-manager/issues/114) and [#115](https://github.com/Asynthetic/visual-manager/issues/115) have implementation and regression coverage. Reconcile final platform evidence before changing issue state.
- [#93](https://github.com/Asynthetic/visual-manager/issues/93) has a conservative guard for detectable ambiguity. Reused metadata and identical samples remain limitations. [#94](https://github.com/Asynthetic/visual-manager/issues/94) still needs its physical-media matrix and network workflow disposition.
- [#95](https://github.com/Asynthetic/visual-manager/issues/95) remains a physical operator gate. [#96](https://github.com/Asynthetic/visual-manager/issues/96) still requires Developer ID and signed update/file-access checks.
- Embedded-preview disclosure, the bounded inspector, and in-app playback have native implementations. Preserve [#97](https://github.com/Asynthetic/visual-manager/issues/97), [#73](https://github.com/Asynthetic/visual-manager/issues/73), [#61](https://github.com/Asynthetic/visual-manager/issues/61), [#98](https://github.com/Asynthetic/visual-manager/issues/98) and [#116](https://github.com/Asynthetic/visual-manager/issues/116) for their full fidelity, corpus, lifecycle and runtime evidence.
- Linux #99 watching is implemented. macOS watching remains open. #100 has Linux ARW/DNG and poster support. Linux HEIC remains open. #101 has measured Linux improvements from III-B. #102–105 and #50 have native curation implementations, with their broader and platform-specific acceptance evidence still tracked. The release changes no issue's scope. #117, #119–122 and #39 remain future work.

## Packaging and decision

See [native alpha release notes](NATIVE-0.1.0-ALPHA.1.md) and the [packaging guide](NATIVE-PACKAGING.md) for source builds, workspace association, install and rollback. The generated qualification record and artifact manifest accompany the candidate outside Git. They pin the exact candidate SHA and tree, commands and test counts, hardware and performance evidence, artifact checksum, signing status and release decision. Use those records for approval. The proposed tag is `native-v0.1.0-alpha.1`. It belongs on the exact merged and qualified tree after operator approval.
