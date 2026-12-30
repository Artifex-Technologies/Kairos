<h1 align="center">Kairos</h1>

<p align="center">More frames on the screen than the game draws.</p>

<p align="center">
  <a href="#use-it">Use it</a> ·
  <a href="DESIGN.md">How it works</a> ·
  <a href="#build-it">Build it</a>
</p>

<p align="center"><a href="LICENSE"><img src="https://img.shields.io/badge/license-MPL--2.0-blue.svg" alt="License"></a></p>

Kairos is frame generation for Labyrinth OS. It looks at two frames of a game, works out what moved, and draws the ones in between. It
works for native Vulkan games and for Proton games. **It is our own and needs no other app.**

> **An early preview.** It has run in a handful of games so far.

## What it brings

| Measured on 2026-11-05 | The game draws | You see |
| --- | --- | --- |
| Stray (Unreal Engine 4, Proton) | 60 a second | 120 a second |
| vkcube, a test program | 90 a second | 180 a second |

It costs about 0.6 ms of the graphics card for each frame of the game at 1080p. Dead Space 2 (at 3440x1440) and Fallout 4 ran smoothly
with it on a real screen.

## Use it

1. Install it from Agora on Labyrinth OS: Frame generation, preview.
2. Put `kairos %command%` into the game's launch options in Steam, once.
3. Choose Off, 2x, 3x, or 4x for the game in Settings > Games.

## Good to know

- One frame of delay comes with it: the frames in between need the next one first.
- A second graphics card is meant to do the work one day, but that is not supported yet.

## Build it

```sh
cargo build --release
scripts/dev-layers.sh        # both layers and manifests pointing at the builds, in target/layers
VK_ADD_IMPLICIT_LAYER_PATH=$PWD/target/layers ENABLE_KAIROS=1 KAIROS_LOG=1 vkcube
```

## More

| | |
| --- | --- |
| The method, the measurements, the milestones | [Design](DESIGN.md) |
| For other programs | [Contracts](docs/CONTRACTS.md) |
| The version, 1.0.0 since 2026-11-11 | `VERSION`; the package is `kairos-git` `VERSION-<build number>` ([how the numbers work](https://github.com/Artifex-Technologies/Labyrinth_OS/blob/main/docs/VERSIONING.md)) |
| The name | Kairos is the Greek god of the right moment: the added frames are the moments between the game's own. Until 2026-11-07 it was called labyrinth-framegen |

<details>
<summary><b>The Artifex Ecosystem</b></summary>

| Repository | What it is |
| --- | --- |
| [Labyrinth_OS](https://github.com/Artifex-Technologies/Labyrinth_OS) | privacy- and security-first Linux distribution (CachyOS-based), made for gaming too |
| [LykanOS](https://github.com/Artifex-Technologies/LykanOS) | the security edition, built on the same desktop and tools |
| [Yggdrasil](https://github.com/Artifex-Technologies/Yggdrasil) | the desktop environment both systems use (panel, Settings, Agora, Minos, the compositor) |
| [Sarina](https://github.com/Artifex-Technologies/Sarina) | optional local AI assistant that runs on this computer |
| [Heimdall](https://github.com/Artifex-Technologies/Heimdall) | the security agent: watches the computer, its network and Sarina |
| [Limbo](https://github.com/Artifex-Technologies/Limbo) | disposable sandboxes for apps, Windows programs and untrusted files |
| [Kairos](https://github.com/Artifex-Technologies/Kairos) | **this repository**: frame generation for games (a Vulkan layer) |
| [Argus_App](https://github.com/Artifex-Technologies/Argus_App) | desktop console for the Flipper Zero (a qFlipper fork) |
| [Argus_Firmware](https://github.com/Artifex-Technologies/Argus_Firmware) | Flipper Zero firmware fork |
| [Daedalus_CAD](https://github.com/Artifex-Technologies/Daedalus_CAD) | 3D modelling and CAD (SketchUp-style) |
| [Icarus](https://github.com/Artifex-Technologies/Icarus) | vehicle diagnostics and tuning |

</details>
