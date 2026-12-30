<p align="center"><img src="assets/Any2Odyssey-wordmark.png" alt="Any2Odyssey: 2n maps to 2n plus 1" width="520" /></p>

<h1 align="center">Any2Odyssey</h1>

<p align="center"><strong>Continuous desktop 3D for the Samsung Odyssey 3D G90XF. Written in Rust.</strong></p>

Any2Odyssey is a tray application that turns capturable on-screen content (wallpaper, desktop icons, app windows, web video, borderless games) into glasses-free 3D on Samsung's Odyssey 3D G90XF, by feeding a continuous desktop capture into the conversion engine that Samsung's Odyssey 3D Hub installs. There is no per-video approval step, Escape stays with your game, and the 3D overlay passes mouse input through to the real desktop underneath.

**Credit.** Any2Odyssey is a Rust reimplementation of [Any2Odd](https://zhandragon.itch.io/any2odd) 0.7.3 by **Zhandragon**, released under the GNU GPL-3.0. The architecture, the Samsung engine integration, the capture and overlay design, the behaviour of every control and the written Help all derive from Any2Odd; Any2Odyssey keeps the same license (see [LICENSE](LICENSE) and [NOTICE](NOTICE)). Any2Odd in turn credits Any2C1 (CubeVi) for the continuous-conversion workflow and PortalAI (Zhandragon) for its visual style. Any2Odd's source accompanies its itch.io release; the GitHub repository it names is not public. If this program is useful to you, consider supporting the upstream author through that page.

**Status: 1.1.7 is the current release; 0.8.0 is the last Windows build confirmed on hardware** (the 0.8.1 to 1.1.7 checks are listed in the CHANGELOG; 0.9.0 added the Linux edition, 0.9.1 to 0.9.7, 0.9.9, 1.0.1 to 1.0.3, 1.0.7, 1.1.1 to 1.1.3 and 1.1.5 are audit releases (1.1.1 also repairs the Linux Odyssey 3D under Wine 11.23), 0.9.8 repairs the Linux Odyssey 3D after an upgrade of Wine and keeps the viewer's choices between runs, 0.9.4 added the Windows setup program, 1.1.4 repairs the first 3D start on Windows after a graphics driver update, 1.1.6 makes 3D over a game smooth on Windows (no hitch once a second, and the engine and the game share the graphics card), 1.1.7 names a lens board that Samsung's 3D service cannot reach and adds a button that resets its USB connection on Windows, 1.0.0 changes how the Linux live screen's depth follows movement, with four smaller fixes, and 1.1.0 adds fine depth edges, global shortcuts and the switch of the scaler's 3D mode to the Linux edition, each off until chosen). The Rust port runs on a Samsung Odyssey 3D G90XF with an NVIDIA RTX 5090, Odyssey 3D Hub 1.5.1 and Windows 11 (build 26300): install, automatic start, whole-desktop AI conversion and the click-through overlay all behave as described. The hardware record is in the [CHANGELOG](CHANGELOG.md).

[Documentation](docs/) · [Platform support](docs/PLATFORMS.md) · [Porting map](docs/PORTING.md) · [Testing](docs/TESTING.md) · [Report an issue](https://github.com/jlobue10/Any2Odyssey/issues)

## A look inside

Rendered with `Any2Odyssey --screenshot` in an isolated preview (no conversion running). The default 980 × 780 window, light and dark.

| Light | Dark |
| --- | --- |
| [![Controls, light](docs/assets/controls-light.png)](docs/assets/controls-light.png) | [![Controls, dark](docs/assets/controls-dark.png)](docs/assets/controls-dark.png) |
| [![Help, light](docs/assets/help-light.png)](docs/assets/help-light.png) | [![Help, dark](docs/assets/help-dark.png)](docs/assets/help-dark.png) |

## What it does

- Whole-desktop AI conversion, enabled by default when the app opens; selected-window and follow-active-window capture as experimental alternatives; manual side-by-side input for sources that already contain a stereo pair.
- Click-through 3D output that can stay above apps without taking keyboard focus; Ctrl+Alt+F8 restores it.
- GPU capture with a bounded frame queue, exclusion of the output from capture (no feedback trails) and exclusion of the hardware cursor (no delayed duplicate pointer). HDR desktops are normalized to SDR.
- Depth strength and pop-out controls, automatic start, automatic worker recovery, minimize/close to tray, a themed light/dark controls window with built-in Help (F1), tray and jump-list commands.
- An About page with the version, build and installation record, and a check of GitHub Releases for a newer version: on request, or once a day when the controls open (switchable). Nothing is downloaded or installed automatically.
- A single native executable. No .NET runtime, no Visual C++ Redistributable, no bundled DLLs.

Automatic side-by-side detection is not implemented. Select side-by-side manually when the source already contains a stereo pair.

## Before you buy: DRM and fullscreen limits

- **Netflix and other DRM-protected video are unsupported.** Protected playback can block Windows screen capture, leaving black or missing video. Any2Odyssey cannot convert or bypass protected video.
- **Exclusive fullscreen is unsupported.** Switch games to **Borderless Fullscreen** (Windowed Fullscreen) or **Windowed** mode. Compatibility varies by game, graphics API, overlays and anti-cheat.
- **A game and the 3D engine share one graphics card.** The engine needs a large part of it (about 40 % of an RTX 5090 at 60 frames a second), and 60 of the game's frames a second are shown. When a game leaves the engine too little, Any2Odyssey paces the engine and has Windows serve it first, and the game gets the rest: on an RTX 5090, about half the frame rate the game has without 3D. A frame limit of 60 (or 120) in the game gives the evenest picture and wastes nothing. `ANY2ODYSSEY_GPU_SHARING=off` in the environment turns the sharing off.

## Requirements

These apply to the full Windows converter. A controls-only installation needs only the Windows row and cannot convert to 3D.

| Component | Required / tested |
| --- | --- |
| OS | Windows 11 x64, 24H2 (build 26100) or newer |
| Display | Samsung Odyssey 3D G90XF, primary monitor, landscape 3840 × 2160 |
| Connection | DisplayPort and the monitor's USB upstream connection; working `3D Stereo WebCam` |
| GPU | NVIDIA RTX 5090 (Any2Odyssey 0.8.0, driver 621.14) and RTX 4090 (upstream Any2Odd) confirmed; the engine receives a fixed 16,384-core hint. Other GPUs are unvalidated |
| Samsung software | Odyssey 3D Hub 1.5.1 and its installed LeiaSR dependencies, in their default `C:\Program Files` locations |
| Install | 64-bit Windows PowerShell 5.1 for the installer scripts. For the full converter, a Windows account that is itself an administrator: elevation is used only to place the worker beside Samsung's engine, but it has to be approved by the account that will use Any2Odyssey. A standard account can install the controls only |

**Who supplies what:** Any2Odyssey supplies the desktop controls, capture, click-through/window management and the worker that loads Samsung's engine. Windows supplies Win32/DWM, Windows Graphics Capture and Direct3D/DXGI. Samsung supplies the conversion engine and AI assets; Samsung/Leia components provide tracking, calibration and optical output. No Samsung or Leia binaries, models or calibration files are included or redistributed.

The app and installer check the exact `ConversionWrapper.dll` SHA-256 of the supported Hub build:

```text
0116b33697ca0192fbe26da96cb9e2592599c0cacfbb1129ae03e445cb3a840b
```

A different engine stops installation and conversion with a compatibility message. Do not remove this check to try an unknown engine.

## Install

### Full Windows 3D converter

1. Install and configure Samsung Odyssey 3D Hub and verify that its ordinary 3D playback works. Stop Samsung's separate 3D player.
2. Download the setup program, `Any2Odyssey-<version>-windows-x64-setup.exe`, from [Releases](https://github.com/jlobue10/Any2Odyssey/releases) and verify it against the attached `.sha256`. To verify in PowerShell, from the folder that holds both downloads (prints `True` when the file is intact; on Linux, macOS or Git Bash use `sha256sum -c` with the `.sha256` file):

   ```powershell
   $file = (Get-Item .\Any2Odyssey-*-windows-x64-setup.exe).FullName
   (Get-FileHash $file -Algorithm SHA256).Hash -eq (Get-Content "$file.sha256").Split(' ')[0]
   ```

   The `.sha256` file shows that the download is intact. That the file was built by this repository's release workflow from the tagged source is a separate check, made with the [GitHub CLI](https://cli.github.com): `gh attestation verify <file> -R jlobue10/Any2Odyssey`. Releases later than 0.9.0 carry that record, for the Windows files and for both Linux files; 0.9.0 and earlier have none.

   The setup program exists from 0.9.4 on and is not code-signed, so Windows SmartScreen may stop a freshly downloaded copy with "Windows protected your PC": after the checks above, choose **More info**, then **Run anyway**. `Any2Odyssey-<version>-windows-x64.zip` beside it holds the same files with scripts in place of the setup window, for anyone who prefers to read what runs, and for a PC where an unsigned program may not run: verify it the same way, extract the whole ZIP to a normal folder (`Install.cmd` cannot run from inside the ZIP preview) and use `Install.cmd` wherever the steps below say setup program. The two install the same thing through the same installer, and either can update or repair an installation the other made.

3. Run the setup program, choose **Full converter**, and approve the elevation prompt **with the Windows account you are signed in to** (it has to be an administrator account; see below). The setup program itself needs no administrator rights: do not start it with **Run as administrator**. With the ZIP, double-click **Install.cmd** instead, or from 64-bit PowerShell as administrator in the extracted folder:

   ```powershell
   powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
   ```

4. Open **Any2Odyssey** from its desktop or Start menu shortcut as your normal user. By default, conversion starts when the app opens. It does not register itself to start at Windows sign-in.

Administrator access is needed only to install the worker beside Samsung's engine, but the account matters: the application, its shortcuts and its settings are per user and are installed for the account that approves elevation. If the prompt asks for an administrator's user name and password, you are signed in to a standard account; entering another account's credentials is detected and refused, and nothing is installed. Do not work around that with **Run as administrator** on the setup program or `Install.cmd` either: that installs Any2Odyssey for the administrator account (the setup program asks before it does, and the installer prints which account it is installing for). Sign in to the administrator account that will use Any2Odyssey and run setup there. A standard account can install the controls only (**Desktop controls only** in the setup program, **Install-GUI.cmd** in the ZIP), except on a PC that already has a full installation, where the controls-only installer refuses to install beside the shared worker.

The worker and its uninstall helper in Program Files exist once per PC: a full installation from a second Windows account replaces them (the setup program says so and asks before the elevation prompt, `Install.cmd` prints it before that prompt; a silent run of the setup program says so afterwards and in its log) and makes that account their owner for uninstall purposes. Every account's Any2Odyssey has to be the same release as that one worker, so the installer refuses a package that is older than the worker already on the PC (the setup program asks whether to go ahead; `-AllowDowngrade` is the ZIP's way): keep the accounts on the same release. No restart is needed. The installer does not patch Samsung's executables or DLLs. For a read-only check run `install.ps1 -CheckOnly` from the ZIP; add `-ControlsOnly` to check a GUI-only installation. See [installer/README.md](installer/README.md), also for the setup program's switches for an unattended installation.

### Windows controls without a 3D setup

On a PC without Odyssey Hub or the Samsung display, run the setup program and choose **Desktop controls only** (it is preselected when it finds no Odyssey Hub), or double-click **Install-GUI.cmd** in the extracted ZIP. It installs the controls, tray and Help under your Windows account with no administrator access, and appears as **Any2Odyssey (controls only)** in Installed apps. 3D conversion is unavailable in this mode. Install the Samsung setup later and run the setup program again with **Full converter** (or **Install.cmd**) to add full conversion while keeping your settings.

### Upgrading and migrating from Any2Odd

Run the new release's setup program (or extract its ZIP into a new folder and run `Install.cmd`); the installer reports install, upgrade or same-version repair and preserves preferences and logs. It refuses to replace a newer installed version. To go back to an older release on purpose, run that release's setup program and answer Yes when it asks (releases before 0.9.4 have none: open a terminal in the extracted folder and run `.\Install.cmd -AllowDowngrade`, or `.\Install-GUI.cmd -AllowDowngrade` for a controls-only installation); or uninstall first, after which any release installs as a fresh installation.

Any2Odyssey does not replace an installed Any2Odd: it uses its own folders (`%LOCALAPPDATA%\Any2Odyssey`), worker name, registry key and IPC names. Whenever its own `%LOCALAPPDATA%\Any2Odyssey\settings.json` is absent, including on first launch, it imports Any2Odd's conversion preferences if that file exists and can be read (an unreadable Any2Odd file is noted in `companion.log` and skipped; the controls then start with defaults except that automatic conversion and the daily update check are off until you turn them on); deleting `%LOCALAPPDATA%\Any2Odyssey` for a complete reset therefore re-imports them rather than giving defaults, so also delete or rename Any2Odd's `%LOCALAPPDATA%\Odyssey3DCompanion\settings.json` for true defaults. Both can stay installed, but run only one at a time because both drive the same Samsung engine.

### Uninstall

1. Quit Any2Odyssey from its tray menu (**Quit completely**). The uninstaller asks a running instance to quit and waits up to 12 seconds, but a clean exit first is simplest. On a shared PC, also quit it in any other signed-in account before a full uninstall or a full installation: the conversion worker cannot be replaced while another account is converting, nor removed while Any2Odyssey runs in any account, and the message names that Windows session.
2. Open Windows **Settings → Apps → Installed apps**, find **Any2Odyssey** (or **Any2Odyssey (controls only)**) and choose **Uninstall**. This runs the `Uninstall.ps1` that the installer placed in `%LOCALAPPDATA%\Programs\Any2Odyssey` (Installed apps adds `-Pause`, which keeps the window open until a key is pressed when something fails or when the uninstaller has a notice for you, such as a worker it left in place for another account). A full installation requests elevation once for a protected worker-removal helper in Program Files; a controls-only installation needs no elevation. Equivalent command from PowerShell:

   ```powershell
   powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Any2Odyssey\Uninstall.ps1"
   ```

Run the uninstaller as your normal user and approve the helper using the same account. When UAC is disabled, or you are signed in as the built-in Administrator, there is no prompt to approve: the uninstaller runs the helper directly, and the helper still checks the account and its own path before removing anything. If the helper cannot remove the worker, the uninstaller shows the helper's reason and removes nothing. On a shared PC the worker and helper in Program Files belong to the account that last made a full installation (recorded in `UninstallWorker.owner`): a controls-only uninstall never removes them, and a full uninstall from a different account leaves them alone and says so.

What is removed: `Any2Odyssey.exe`, the icon, LICENSE/NOTICE/third-party notices, `USER-GUIDE.html`, `Uninstall.ps1` and `version.json` from `%LOCALAPPDATA%\Programs\Any2Odyssey`; `Any2OdysseyWorker.exe` from `C:\Program Files\Odyssey 3D Hub\Conversion`, and `C:\Program Files\Any2Odyssey\UninstallWorker.ps1` with its `UninstallWorker.owner` marker and, if an earlier attempt failed, its `UninstallWorker.result` note (full installs only); the desktop and Start menu shortcuts that point at this installation; and the `HKCU\...\Uninstall\Any2Odyssey` registration. The emptied `%LOCALAPPDATA%\Programs\Any2Odyssey` folder is removed too (it stays if you placed other files in it). Nothing else in Samsung's folders is touched, and no reboot is needed.

What is kept, on purpose: Samsung's Odyssey 3D Hub and LeiaSR software; your preferences, theme, logs and the installer's `install-result.json` record in `%LOCALAPPDATA%\Any2Odyssey`; and `Samsung-OverlaySettings-before.json` in that folder, the copy of Samsung's overlay settings taken before the first conversion. That copy holds Samsung's untouched values only if `OverlaySettings.json` already existed then; if Samsung's file was absent at the first conversion, Any2Odyssey created it, and the backup taken at the next start holds Any2Odyssey's own values, so there is nothing of Samsung's to restore in that case. Delete `%LOCALAPPDATA%\Any2Odyssey` yourself if you want a complete reset (see the note above about Any2Odd preferences being re-imported). To put Samsung's original depth/pop-out values back, close Odyssey 3D Hub and copy that backup over `%USERPROFILE%\AppData\LocalLow\Samsung\Odyssey3DHubUI\SettingsData\OverlaySettings.json`; the uninstaller does not do this automatically because the file may hold newer Samsung settings of your own.

An installed Any2Odd is separate and keeps its own entry in Installed apps; uninstall it through that entry if you no longer want it.

## Controls

| Action | Control |
| --- | --- |
| Turn 3D on / off | Button, tray menu, taskbar jump list, or **Ctrl+Alt+F10** |
| Show controls | Tray double-click, desktop shortcut, or **Ctrl+Alt+F9** |
| Restore overlay without taking game focus | **Ctrl+Alt+F8** or the tray menu |
| Help | **F1** or the Help button |
| About, version and update check | **About** button, right-click or tray menu; `Any2Odyssey --check-updates` from a terminal |
| Apply capture / input / depth / overlay changes | **Apply settings / restart conversion** |

Preferences live in `%LOCALAPPDATA%\Any2Odyssey\settings.json`; the theme choice and the time of the last update check in `ui-settings.json`; `companion.log` (and `companion.old.log`, the previous log once it has passed 4 MiB) and the JSON status files in the same folder. Review and redact window titles, user names and paths before sharing logs.

## Linux

The Linux build is a stereo viewer: it opens a side-by-side image and shows it as red/cyan anaglyph or side by side, in a preview and in an output window you can place on any display and make full screen, and exports PNG. On an Odyssey 3D it can also (experimental) show the picture glasses-free through Leia's own weaver, with the lens on and the picture following your eyes, and show one of your screens live in 3D that way. Samsung's conversion engine does not exist on Linux, so nothing of Samsung's runs there: 2D → 3D uses an open depth model (Depth Anything V2 Small), for images and for the live screen. The lens, the eye tracker and the weaver are Leia's, and they need a Windows installation: the expected set-up is a dual-boot PC with Windows and the Odyssey 3D Hub on a drive Linux can mount, which has run this monitor in 3D at least once (a BitLocker-encrypted drive has to be unlocked first; details in [docs/LENS-SWITCH.md](docs/LENS-SWITCH.md)). `contrib/wine-lens/setup.sh` copies that installation of Leia's Windows SR runtime (it comes with the Odyssey 3D Hub) into a Wine prefix and builds the small stand-ins Wine needs to run it; nothing of Leia's or Samsung's is distributed here. See [docs/LENS-SWITCH.md](docs/LENS-SWITCH.md) for how it works, what it needs and what has been checked. Without that setup the viewer still has its own lens interleave, which uses numbers you calibrate yourself and does not follow your eyes. The live screen can be the Odyssey's own desktop on KDE Plasma 6; on other desktops it has to be another display. **Global shortcuts** (off until ticked) asks the desktop for shortcuts that work while another window has the keyboard: Ctrl+Shift+1 for the output, 3 and 4 for depth, 5 and 6 for pop-out, where the desktop's portal has them (KDE Plasma 6), and what a key did is shown in the Odyssey's picture for a moment; used on the monitor's own desktop on 2026-11-27. Not there yet: the tray icon. Since 1.1.0 the viewer's page has three choices that are off until ticked, each taken from [odysseyvk-linux](https://github.com/the-cave-dweller/Odyssey3d-linux) (the-cave-dweller, MIT): **Fine edges** for AI depth, **Global shortcuts** (above), and **Scaler 3D mode (experimental)** for the Odyssey 3D output, which needs `any2odyssey-setup --scaler` or `install.sh --scaler` once for its udev rule (`docs/LENS-SWITCH.md`).

From 0.9.0 each [release](https://github.com/jlobue10/Any2Odyssey/releases) has two Linux files (x86_64), each with a `.sha256`: `any2odyssey-<version>-1-x86_64.pkg.tar.zst` for Arch-based distributions (Arch, CachyOS, EndeavourOS, Manjaro), installed with `sudo pacman -U <file>` (it brings the udev rules; run `any2odyssey-setup` afterwards for the depth model and the Odyssey 3D), and `Any2Odyssey-<version>-linux-x86_64.tar.gz` for others (built on Ubuntu 24.04). Check a download with `sha256sum -c <file>.sha256` and, for releases later than 0.9.0, with `gh attestation verify <file> -R jlobue10/Any2Odyssey` (see the Windows steps above). In the archive, `./install.sh` installs the program for your user and then asks about each further step: the packages it needs, the udev rules for the Odyssey 3D, the depth model, and the Wine side of the Odyssey 3D from a mounted Windows drive that has the Odyssey 3D Hub. A Windows drive it finds by itself is used only when exactly one is mounted and it is not a removable one (with `--yes`, only when it is plainly a drive inside the machine); for Windows on a USB drive, a memory card or a network share, or when several mounted drives have one, name it with `--windows-root DIR` (`any2odyssey-setup` takes the same option). Steps that need root use sudo for that step only; `--dry-run` shows what it would do and `--uninstall` removes it. It knows the package names of the Arch, Debian/Ubuntu, Fedora and openSUSE families and has been run on CachyOS and, without an Odyssey 3D, on Debian, Ubuntu, Fedora, openSUSE Tumbleweed and AlmaLinux 10 (`docs/PLATFORMS.md` names the releases); the program needs glibc 2.35 or newer, and 2D → 3D needs ONNX Runtime 1.17 or newer, which Ubuntu 24.04 and Debian 12 do not package (`INSTALL.txt` in the archive says which releases do). With an NVIDIA GPU, CUDA 13 and cuDNN 9, `depth-runtime/setup.sh` (beside `install.sh` in the archive; `/usr/share/any2odyssey/depth-runtime/setup.sh` in the Arch package) makes a live screen's depth maps several times as fast, through TensorRT: `INSTALL.txt` and the notes of 1.0.5 in the CHANGELOG say what it downloads and needs. After updating Any2Odyssey, run the Odyssey 3D step again (`./install.sh` from the new archive, `any2odyssey-setup`, or `setup.sh` itself): the Wine side stays as the earlier version built it until then, and the camera bridge and its counterpart under Wine, which now authenticate each other, are built together by that step. Or build the package from a checkout:

```sh
git clone https://github.com/jlobue10/Any2Odyssey.git
cd Any2Odyssey/packaging/arch
makepkg -si
```

The published Linux files are new in 0.9.0 and have not been installed and run by a person yet; what was run is a build from the same source. The viewer has been run under WSL 2 and, for the lens, eye tracking and the Odyssey 3D output (a still image and a live screen), on a CachyOS desktop with a G90XF. See [docs/PLATFORMS.md](docs/PLATFORMS.md) for what works, what does not and what has been tested.

## Building from source

```sh
cargo build --release            # on Windows x64: the full converter
cargo build --release -p any2odyssey   # on Linux: the viewer (needs the PipeWire development files and clang)
cargo test --workspace
cargo run -p any2odyssey-iconmaker -- assets   # regenerate icon and wordmark
```

On Windows, `scripts/package.ps1` stages the release ZIP. The repository layout is described in [docs/PORTING.md](docs/PORTING.md).

## License

GPL-3.0-only. Copyright (C) 2026 Jonathan LoBue; derived from Any2Odd, Copyright Zhandragon. See [LICENSE](LICENSE), [NOTICE](NOTICE) and [THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).
