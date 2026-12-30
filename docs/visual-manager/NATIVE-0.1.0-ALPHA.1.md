# Visual Manager Native 0.1.0-alpha.1

The first independently versioned preview supports Apple silicon Macs. Linux is an experimental source build for the qualified NVIDIA/Xorg configuration. The existing Tauri app keeps its separate installation and settings.

- Browse photos and supported video formats in a spatial canvas. Flag, filter, arrange, rotate and compare photos without modifying the source media.
- Save and reopen `.vmanager` workspaces. Undo and recovery preserve edits after an interrupted or uncertain save. On macOS, save workspaces to local APFS. Use **Save As…** to move workspace publication from a FAT32, exFAT or network volume to APFS. Linux accepts its qualified local filesystems. The app can open existing workspaces from other readable destinations.
- A file with uncertain identity stays unresolved until you confirm it. If files were moved, use **Look for Files Again** or **Locate Missing File…**. A copied collection that lost its timestamps can require confirmation.
- Selected-video playback is silent. RAW previews show the embedded image when available. HDR, RAW development and maximum-resolution inspection remain outside this alpha. On Linux, use a build with compatible FFmpeg libraries for trusted libraries of local video. Set `VISUAL_MANAGER_VIDEO=off` to disable Linux video decoding.

Build and verify the macOS bundle using the [packaging guide](NATIVE-PACKAGING.md). An ad-hoc-signed build is for evaluation on the Mac that built it. For a Linux source build, see the [Linux instructions](NATIVE-SMOKE.md#linux). The [closure record](CAMPAIGN-III-CLOSURE.md) describes the supported platform and storage limits and the operator checklist.

Quit before updating. Keep the previous native bundle until the new one opens your workspace. To roll back, quit and restore the previous bundle using the same name and installation path. The native workspace stays at format v1. Back up important workspaces before testing a preview.
