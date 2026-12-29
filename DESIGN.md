# Kairos: design and milestones

Named Kairos on 2026-11-07 ("labyrinth-framegen" was its working name). Frame generation for Labyrinth OS: more frames on the screen than a game draws, made
by estimating motion between two game frames and drawing the frames in between. Our own: no Lossless Scaling, no lsfg-vk.

## Why our own

- lsfg-vk (the Linux port of Lossless Scaling's frame generation) is CC BY-NC-ND 4.0: it cannot be changed or bundled, and
  it needs the paid Lossless Scaling app's files. It has no dual-graphics-card mode.
- This project is MPL-2.0 like the rest of the ecosystem, needs nothing to buy, and is built into Labyrinth: settings in
  Yggdrasil Settings > Games, a second card supported by design.

**Clean room:** lsfg-vk's and Lossless Scaling's code and shaders are never read or copied. The method comes from public
literature on motion-compensated frame interpolation (block matching, optical flow, occlusion handling) and from open
material such as AMD's FidelityFX SDK (MIT) if it is used, with its notice kept.

## How it works

A Vulkan layer (`VK_LAYER_KAIROS_x86_64` and `_x86`, implicit, loaded only with `ENABLE_KAIROS=1`). It covers
native Vulkan games and every Proton game (DXVK and VKD3D-Proton draw through Vulkan).

1. **Swapchain:** when the game makes its swapchain the layer asks for `multiplier` more images, copy usage, and FIFO
   presentation (one image per refresh, which is what spaces the frames evenly).
   A game can list more present modes for a swapchain and name one with each frame (swapchain maintenance, as DXVK does): both
   say FIFO on their way to the driver, in copies of what the game handed in (src/modes.rs).
2. **Present:** for each game frame, the layer acquires `multiplier - 1` more images, draws the frames in between into
   them, presents them, then presents the game's frame. The game is held to refresh / multiplier; the screen gets the full
   refresh. One game frame of latency is inherent: the frames in between need the next game frame.
   The wait for those images is what holds a fast game to the screen, and it ends after half a second: many times what a
   screen takes, so it runs out only when none come back, as when nobody sees the window. That frame goes with as many added
   ones as there are images for, at even moments, or with none, and from then on the layer only asks and does not wait, until
   enough images come round again. A frame that went without was not copied, so nothing is drawn between it and the next one:
   that one's added frames are copies.
   When the driver refuses a call this needs (the window has a new size, its surface is gone, no memory is left), that
   swapchain gets no more added frames: the game's own go straight to the driver, and the next swapchain the game makes, as
   it does after a resize, starts afresh. What the failed call left behind (images nobody shows, signalled semaphores) goes
   with the swapchain. When only the frame generator cannot be made, what there was of it is let go of at once, and the added
   frames are copies.
   What a present waits for (its `ready` semaphore) belongs to the image it shows: that the present is over, only the image
   coming back tells.
3. **Frames in between** (milestone 3): the game frame is blitted into the layer's own half-float images (sRGB becomes
   linear); four compute passes (shaders/): `luma` (brightness at a quarter size), `motion` (a vector per 16x16 block: an
   exhaustive +-48 px search at quarter size, then +-3 px at full size, with a small preference for less movement; one
   work group of 64 threads per block, the search area in shared memory),
   `smooth` (3x3 vector median, removing lone wrong vectors), and per added frame `interp` (both frames sampled along the
   vector at time t, blended; where they disagree, the nearer frame alone). The result is blitted into the acquired
   swapchain image.
4. **Second card** (milestone 5): the game draws on card A; the layer copies each frame to card B (external memory, or host
   memory as the fallback) and generates and presents there, with the monitor on card B.

**Locks:** each swapchain has its own, held while one of its frames is presented. The one for all the layer knows is held only
to look something up, never through a call to the driver, so a thread that waits there for a hidden window holds up no other.

Settings: Settings > Games switches it per game (since milestone 6, through the launcher below). For testing, the environment:
`KAIROS_MULTIPLIER` (2 to 4), `KAIROS_LOG=1`
(rates every two seconds on stderr), `KAIROS_MODE=copy` (copies instead, to compare),
`KAIROS_DEBUG=flow` (the added frames show the motion as colour: grey still) or `=mark` (a magenta square in
their top left corner), `KAIROS_LOG_FILE=path` (the log appended to a file: a Proton game's stderr goes nowhere
anyone sees).

**Per game (the launcher):** `kairos %command%` in a game's Steam launch options, once. It reads
`~/.config/kairos/games.conf` (`<Steam app id> <off|2|3|4>` per line, `default <...>` for the rest; Settings >
Games writes it; the old `~/.config/labyrinth-framegen/games.conf` is read while the new one does not exist) and switches the layer on with that multiplier, or starts the game untouched. Steam gives the game its id
(SteamAppId, SteamGameId or STEAM_COMPAT_APP_ID). `tests/launcher.sh` checks it.

Packaged as `kairos-git` (Labyrinth_OS packages/pkgbuilds; it replaces `labyrinth-framegen-git`): /usr/lib and /usr/lib32
libraries, both manifests in /usr/share/vulkan/implicit_layer.d, /usr/bin/kairos, and /usr/bin/labyrinth-framegen pointing at it so
launch options written before the rename still start their game. The settings variables are `KAIROS_*`; the old
`LABYRINTH_FRAMEGEN_*` names are still read.

From a build folder instead (development):
`VK_ADD_IMPLICIT_LAYER_PATH=/path/to/Kairos/target/layers ENABLE_KAIROS=1 %command%`
It reaches Proton games through Steam's container (pressure-vessel) as it is.

## Milestones

| | What | State |
|---|---|---|
| 1 | The layer loads, sees instances, devices, swapchains and presents | done 2026-11-05 |
| 2 | Extra presents per game frame, as copies: plumbing and pacing | done 2026-11-05: vkcube 90 game fps / 180 shown at x2, 60 / 180 at x3 (180 Hz) |
| 3 | Real frames in between: motion estimation and interpolation (compute shaders) | first version 2026-11-05: added frames are real in-between frames (vkcube: a clean cube, slightly soft edges), no validation errors; holds 90/180 at 1080p, but the card is about 87 % busy: far too heavy |
| 4 | Measured and made light | measured 2026-11-05. GPU timestamps per step (`KAIROS_LOG=1`). At 1080p the motion search took 8.0 ms of 8.3: one thread per block left the card idle. Now one work group of 64 threads per block (search area in shared memory, a reduction): **0.31 ms**; the whole generator **0.64 ms per game frame** (copy in 0.07, brightness 0.06, motion 0.31, smoothing 0.01, frames out 0.19), same motion quality. **First real game (2026-11-05): Stray** (Unreal Engine 4, DX11 through Proton Experimental, inside Steam's container): the layer loads into the game process, generates at 1080p for **about 0.6 ms** a game frame, 60 game fps (its menu cap) to 120 shown. Screenshots cannot judge the added frames (grim captures whichever image the compositor holds, 0 of 12 or 4 of 4 depending on timing): that took eyes, below |
| 5 | Second card | not built (see Known limitations) |
| 6 | Settings > Games: per-game switch and multiplier; a package in Labyrinth's repository; a 32-bit build for old Proton games | **done 2026-11-05**: 32-bit build (Dead Space 2, 32-bit DirectX 9, at 3440x1440: about 1.1 ms a game frame); the launcher `kairos %command%` and `games.conf`; Settings > Games lists every installed Steam game with Off / 2x / 3x / 4x; package `labyrinth-framegen-git` (Labyrinth_OS recipe), published to Labyrinth's repository and offered in Agora as Frame generation (preview) |

**On a real screen (2026-11-06):** the owner played Dead Space 2 and Fallout 4 with the layer on; both ran smoothly.

## Known limitations

- **Second card** (milestone 5) is not built: the layer generates and presents on the card the game draws on.
- **Measured at 1080p and 3440x1440 only**; 1440p and 4K timings and the added latency (one game frame is inherent) are not
  measured.
- **A hidden window can make a game stand still that would go on without Kairos.** The layer's own wait ends (above), but it
  turns the game's present mode into FIFO, and then the driver waits for the screen: when the game asks for its next image and
  all are handed in, or, with Mesa on a Wayland compositor without the fifo protocol, in the present itself. A game with FIFO of
  its own (vsync on) stands still there without Kairos too: on 2026-12-23 vkcube, behind another window in `cage` for 8 seconds,
  stood in one present for 8 seconds with Kairos and without. With MAILBOX (vsync off) it went on without Kairos, and stood
  still with it. Yggdrasil's compositor has the protocol and lets a hidden window go on about once a second. I leave it at that:
  to give a game its own mode back while it is hidden takes an extension the game itself has to ask for. The game's other
  threads go on, except those that want to use the same queue.
- **One error ends the added frames of a swapchain**, a moment without memory too: a game that never makes another swapchain (at
  a new size or resolution it does) goes on without them until it is started again. With `KAIROS_LOG=1` a line says so.
- **One chip's job only:** Kairos does frame generation; giving a second graphics chip other roles (compute for Sarina or
  Heimdall) is not built.

## Testing

- `cargo test` (no GPU). `src/standin.rs` is a stand-in for the driver that notes what the Vulkan specification forbids. A
  small game runs on it at 2x, 3x and 4x while each call of the layer that can fail is refused in turn (out of date, surface
  lost, device lost, no memory); it must go on, with added frames again in its next swapchain. A second one lets go of a frame
  that was refused for lack of memory instead of presenting it again. All of it also with a window nobody sees for a while.
- `scripts/dev-layers.sh` builds the 64-bit and 32-bit layers and writes both manifests to `target/layers`; then, in the
  nested test desktop (Yggdrasil `scripts/screenshot-desktop.sh`):
  `VK_ADD_IMPLICIT_LAYER_PATH=$PWD/target/layers ENABLE_KAIROS=1 KAIROS_LOG=1 vkcube`.
  The installed manifests (`data/*.json`) point at /usr/lib and /usr/lib32.
- With `VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation` (vulkan-validation-layers): zero messages expected, also with its
  synchronisation checks (`khronos_validation.validate_sync = true` in a `vk_layer_settings.txt`, and for what the shaders read
  and write `khronos_validation.syncval_shader_accesses_heuristic = true`), and on a surface without a window
  (`VK_EXT_headless_surface`) as well.
- On the processor alone: Mesa's software driver (package `vulkan-swrast`, `VK_DRIVER_FILES` pointing at its `lvp_icd` file),
  `cage` with `WLR_BACKENDS=headless WLR_RENDERER=pixman`, in it `Xwayland :7 -ac -shm -extension GLX -geometry 1280x720`, and
  on that `vkcube --wsi xcb`. When `xdotool windowsize` keeps changing its window, this driver answers "out of date" again and
  again; until 2026-12-22 the layer froze the program there. `vkcube --wsi wayland` needs no Xwayland, and a second one started
  in the same `cage` hides the first.
- Shaders are compiled for Vulkan 1.0 (SPIR-V 1.0), so games that ask for 1.0 (vkcube does) accept them.
