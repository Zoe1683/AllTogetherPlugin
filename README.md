<p align="center">
  <img src="assets/icons/AllTogetherPlugin-128.png" alt="AllTogetherPlugin logo" width="128">
</p>

# AllTogetherPlugin

VST3/CLAP hosting plugin and standalone application for Windows 11 x64 and Linux x86_64 (Rust +
nih-plug): a node graph for hosting VST3 and CLAP plugins, routing audio and MIDI, displaying their
interfaces, and saving everything with the DAW project or in a standalone session.

## Building

Prerequisites: stable Rust and a C toolchain with the platform audio/GUI development libraries.

- **Windows** (`x86_64-pc-windows-msvc`): Visual Studio Build Tools. The standalone ASIO support
  compiles the Steinberg ASIO SDK (downloaded automatically to `%TEMP%\asio_sdk` on first build, or
  set `CPAL_ASIO_DIR` to a local copy); pre-generated bindings are checked in under
  `vendor/asio-sys/prebuilt`, so LLVM/libclang is not required.
- **Linux** (Ubuntu 24.04 packages):
  `build-essential pkg-config libasound2-dev libjack-jackd2-dev libx11-dev libx11-xcb-dev libxcb1-dev libxext-dev libxfixes-dev libxcursor-dev libxrandr-dev libxi-dev libxinerama-dev libxss-dev libxkbcommon-dev libgl1-mesa-dev libegl1-mesa-dev libwayland-dev`.

```powershell
cargo build --workspace
cargo test --workspace
cargo xtask bundle together-plugin --release
```

`cargo xtask bundle together-plugin --release` produces the following in `target/bundled/`:

- the standard VST3 bundle (`AllTogetherPlugin.vst3/Contents/x86_64-win/AllTogetherPlugin.vst3` on
  Windows, `AllTogetherPlugin.vst3/Contents/x86_64-linux/AllTogetherPlugin.so` on Linux) and its
  CLAP version `AllTogetherPlugin.clap`;
- the FX variant `AllTogetherPluginFX.vst3` (same per-platform layout) and its CLAP version
  `AllTogetherPluginFX.clap`;
- the standalone executable `AllTogetherPlugin.exe` on Windows, `AllTogetherPlugin` on Linux;
- the scan helper `together-plugin-scan.exe` on Windows, `together-plugin-scan` on Linux, copied
  into each VST3 bundle and next to the CLAP files / the standalone executable;
- the bundled wavetable presets in `assets/wavetables` (also copied into each VST3 bundle next to
  its binary so the Wavetable generator finds them when installed in a DAW);
- the application branding files: `AllTogetherPlugin.desktop`, `icons/AllTogetherPlugin-*.png`
  (16 to 256 px) and `AllTogetherPlugin.ico` (Windows multi-resolution icon). The logo shown in the
  interface top bar and help window is embedded in the plugin binary, and on Windows the icon and
  version metadata are also embedded in `AllTogetherPlugin.exe` and in the VST3/CLAP binaries.

**Windows installation**: copy the `target\bundled\AllTogetherPlugin.vst3` and/or
`target\bundled\AllTogetherPluginFX.vst3` folders into `C:\Program Files\Common Files\VST3`, and/or
copy `AllTogetherPlugin.clap`, `AllTogetherPluginFX.clap` and `together-plugin-scan.exe` into
`C:\Program Files\Common Files\CLAP`, then reload REAPER (or your DAW). On Windows a `.clap` file
does not have a bundle folder: the scanner must be placed next to the `.clap` file (or in
`%APPDATA%\AllTogetherPlugin`, or specified via `TOGETHER_PLUGIN_SCAN_EXE`). For the standalone
version, copy `AllTogetherPlugin.exe` and `together-plugin-scan.exe` into the same folder (for
example `C:\Program Files\AllTogetherPlugin\`).

**Linux installation**: copy `AllTogetherPlugin.vst3` and/or `AllTogetherPluginFX.vst3` into
`~/.vst3` (or `/usr/local/lib/vst3`), and copy `AllTogetherPlugin.clap`,
`AllTogetherPluginFX.clap` and `together-plugin-scan` into `~/.clap` (or `/usr/local/lib/clap`),
then reload REAPER (or your DAW). As on Windows, the scanner must stay next to the `.clap` file (or
be in `$XDG_CONFIG_HOME/AllTogetherPlugin` / `~/.config/AllTogetherPlugin`, or specified via
`TOGETHER_PLUGIN_SCAN_EXE`). For the standalone version, copy `AllTogetherPlugin` and
`together-plugin-scan` into the same folder and keep `AllTogetherPlugin` executable. To add it to
the Linux application menu, copy `AllTogetherPlugin` to `~/.local/bin` (or `/usr/local/bin`),
`AllTogetherPlugin.desktop` to `~/.local/share/applications/`, and each
`icons/AllTogetherPlugin-<N>.png` to `~/.local/share/icons/hicolor/<N>x<N>/apps/AllTogetherPlugin.png`
(16, 24, 32, 48, 64, 128 and 256 px); the desktop window uses the same icon on Windows, where it is
embedded in the executable.

Validation:

```powershell
pluginval.exe --strictness-level 5 --validate "target\bundled\AllTogetherPlugin.vst3"
pluginval.exe --strictness-level 5 --validate "target\bundled\AllTogetherPluginFX.vst3"
together-plugin-scan.exe --plugin "target\bundled\AllTogetherPlugin.clap"
together-plugin-scan.exe --plugin "target\bundled\AllTogetherPluginFX.clap"
```

On Linux use `./together-plugin-scan --plugin target/bundled/AllTogetherPlugin.clap` (and the FX
variant); `host-cli` can also load, list and process both the CLAP and VST3 Linux builds.

`pluginval` (the JUCE version used here) only supports VST3/AU bundles; CLAP plugins are checked by
the scanner, by `host-cli` (loading, ports, parameters and audio processing) and by manual testing
in a CLAP DAW (REAPER, Bitwig, etc.).

## VST3/CLAP variants and standalone version

- **Standard / instrument version (`AllTogetherPlugin`)**: exported as VST3 (single subcategory
  `Instrument`, class ID `TogetherHostVst3`) and as CLAP (ID `com.together.together-plugin`,
  features `instrument`, `audio-effect` and `utility`); the scanner classifies it as `instrument`
  in both VST3 and CLAP. It is used to host instruments and effects in the graph.
- **FX variant (`AllTogetherPlugin FX`)**: exactly the same features as the standard version, but
  with a distinct name, VST3 ID, CLAP ID and bundles, the single VST3 subcategory `Fx` and the CLAP
  features `audio-effect` / `utility` (without `instrument`). The scanner classifies it as `effect`
  in both VST3 and CLAP. It is intended for DAWs that separate instruments from effects; both
  variants (and both VST3/CLAP versions) can be installed side by side. A project created with one
  variant or format cannot be reopened directly in the other (distinct VST3/CLAP IDs): use
  presets/JSON export to transfer a patch.
- **Standalone version (`AllTogetherPlugin.exe` on Windows, `AllTogetherPlugin` on Linux)**: same
  interface and same graph engine as the plugin, without a DAW, through the vendored nih-plug
  *standalone* wrapper (CPAL audio, midir MIDI, baseview window). The complete session (graph,
  modules, macros, hosted plugin states) is automatically saved on exit to
  `%APPDATA%\AllTogetherPlugin\standalone-autosave.json` on Windows or
  `$XDG_CONFIG_HOME/AllTogetherPlugin/standalone-autosave.json` (`~/.config/AllTogetherPlugin/...`)
  on Linux, and restored on the next launch; the interface's presets/JSON export remain available.
  Settings and the scan cache are shared with the plugin.
  - **Audio & MIDI settings (Settings tab)**: the browser's gear tab contains an
    **Audio & MIDI (standalone)** section, only shown in the standalone application. It selects:
    - the **output engine**: `WASAPI` or `ASIO` on Windows, `ALSA` on Linux;
    - the **output device** for that engine (system default or a specific WASAPI endpoint / ASIO
      driver such as ASIO4ALL, FL Studio ASIO, the interface's native ASIO driver);
    - the **sample rate** (44100, 48000, 88200, 96000, 176400 or 192000 Hz);
    - the **bit depth**: 16-bit, 24-bit or 32-bit float. WASAPI uses shared mode with Windows'
      format conversion; ASIO uses the driver's native sample type and applies the selected
      resolution to the output samples;
    - the **buffer size** in samples (64 to 2048, with the latency in ms displayed; the chosen value
      is kept on the next launch and passed to the ASIO driver, including drivers reporting
      power-of-two granularity `-1` instead of always reverting to their preferred 512 samples; it is
      clamped to the driver's supported range, for example 480 for the Steinberg built-in ASIO
      driver or 960 for the Generic Low Latency ASIO driver);
    - the **tempo (BPM)** from 20 to 300 (120 by default, saved with the other settings and applied
      live to the transport without rebuilding the audio stream, so synced LFOs, step sequencers,
      arpeggiators and hosted plugins follow it immediately);
    - the **MIDI inputs** and **MIDI outputs** ports (Windows winmm and Linux ALSA ports through
      midir), chosen from compact dropdown lists like the output device; each list contains
      checkboxes so **several devices can be enabled at once** (the popup stays open while toggling
      them). All enabled inputs are merged live into the same MIDI stream/control-change state, and
      outgoing MIDI is sent to every enabled output. Older single-device settings files are migrated
      automatically.
    Changes are applied with **Apply** without restarting the application (the audio stream is
    rebuilt after the plugin has been reinitialized for the new sample rate); **Refresh devices**
    re-enumerates output and MIDI devices and **Defaults** restores the default configuration. If
    a configuration cannot be opened (unsupported sample rate, driver busy, driver error), the error is shown
    in red and the previous working configuration is restored; MIDI connection problems are shown
    as an amber notice. The settings are saved in
    `%APPDATA%\AllTogetherPlugin\standalone-audio-settings.json` on Windows or
    `$XDG_CONFIG_HOME/AllTogetherPlugin/standalone-audio-settings.json` on Linux and loaded on the
    next launch.
  - **Launching**: double-click `AllTogetherPlugin.exe`, or run the executable from the command
    line. `--help` lists the options: `--backend auto|wasapi|asio|alsa|jack|dummy` (Windows offers
    `wasapi` and `asio`; Linux offers `alsa`), `--output-device`, `--midi-input`, `--midi-output`,
    `--sample-rate` (48000 by default), `--period-size`, `--dpi-scale`, `--tempo` (120 by default),
    `--timesig-num`, `--timesig-denom`. Command line audio/MIDI options act as first-launch
    defaults; an explicit `--backend wasapi|asio|alsa` overrides the persisted engine for that
    launch. On Linux `--backend jack` or `--backend dummy` still select the JACK/dummy backends.
  - **Limitations**: audio input devices are not connected in the standalone application (only the
    synthesised graph output is played; sidechain inputs from a hardware input are not available).
    The DAW sidechain does not exist in standalone mode.

## Formats and folders

- 64-bit VST3 and CLAP (`.vst3`, `.clap`). 32-bit plugins are not supported.
- Up to 64 audio input and output buses per plugin (multi-output instruments such as HALion Sonic
  or Kontakt), each bus up to 16 channels. Zero-channel placeholder buses declared by some
  instruments (for example the `0 In` bus of Waves CR8 Sampler) are not exposed as graph ports
  (so they no longer fail graph compilation) while the plugin still receives its complete declared
  bus layout during processing.
- **Shell modules** exposing several plugin classes from one binary (Waves WaveShell, multi-plugin
  CLAP libraries): the scanned class identifier (VST3 class id or CLAP plugin id) is stored with
  the node and used to load the exact plugin chosen in the browser, including after saving and
  reopening a project; an unknown class id is reported explicitly instead of silently loading
  another plugin from the shell.
- Standard folders:
  - Windows: `C:\Program Files\Common Files\VST3` and `C:\Program Files\Common Files\CLAP`;
  - Linux: `~/.vst3`, `~/.clap`, `$XDG_DATA_HOME/vst3` (`~/.local/share/vst3`),
    `$XDG_DATA_HOME/clap`, `/usr/local/lib/vst3`, `/usr/local/lib/clap`, `/usr/lib/vst3`,
    `/usr/lib/clap` and `/usr/lib/x86_64-linux-gnu/vst3`;
  - plus folders added in the scan tab.
- Scanning runs out of process, one plugin at a time, with a JSON cache. Each plugin gets a 60 s
  timeout, and a timed-out plugin is retried once in a fresh process with twice that budget
  (120 s), so slow-initializing modules (large binaries or plugins starting licensing services on
  first load) are not recorded as false failures. VST3 shell binaries that export no plugin class
  at all (for example an installed Waves WaveShell version whose plugins belong to another shell)
  are skipped silently instead of being reported as scan failures. When a VST3 factory leaves the
  per-class vendor field empty (Native Instruments, Arturia, iZotope, MeldaProduction, Kilohearts,
  ...), the vendor declared by `IPluginFactory::getFactoryInfo` is used instead, so the browser can
  group those plugins under their manufacturer after the next scan.
- **Linux platform notes**: the host plugin's own egui interface, VST3/CLAP hosting, audio/MIDI
  routing, parameters, state, automation and the standalone application work on Linux x86_64.
  Hosted plugin editor windows (`IPlugView`/`clap_plugin_gui`) and thumbnail capture are currently
  Win32-only: on Linux hosted plugins load and process normally, but they report no editor, so
  double-clicking a hosted plugin node cannot open its native window. The low-level keyboard hook
  used to work around REAPER/Ableton shortcut capturing on Windows is not active on Linux; normal
  egui keyboard input works.

## Interface

- **Macro strip**: blue `Matrix`/`Matrice`, yellow `Learn`/`Apprendre` and green
  `Learn MIDI CC`/`Apprendre MIDI CC` buttons on the left (the Matrix toolbar also offers the
  orange `Learn Aftertouch`/`Apprendre Aftertouch` button),
  `Add a macro`/`Ajouter une macro`, red `Panic MIDI` and
  `Capture Thumbnail`/`Capture Miniature` buttons on the right, with a margin at the edges; macro
  buttons (Macro 1, Macro 2…) are centered in the available width and scroll horizontally if
  needed. The button strip automatically switches to a compact size when the center column is
  narrow.
- **MIDI Panic**: the red `Panic MIDI` button immediately sends a `Note Off` for every note still
  held by hosted plugins in the graph (without blocking or allocating on the audio thread), to
  release a stuck key.
- The plugin browser on the left is resizable; the `«` button in its tab row collapses it to a
  narrow 28 px bar, and the `»` button in that bar reopens it (the chosen width is preserved).
- The parameter browser on the right works the same way, with `»` to collapse it and `«` to reopen
  it, in addition to the `Paramètres` button in the footer. Clicking `Paramètres` collapses/expands
  the panel while keeping the side rail with its `«` chevron to reopen it.
- **Settings**: the browser's gear tab (previously "Browser Settings") centralizes all plugin
  settings: **Audio & MIDI (standalone)** output engine/device/sample rate/bit depth/buffer size and
  MIDI ports and in the standalone application (see above), including the transport **Tempo (BPM,
  20 to 300)** used by synced LFOs, Step Sequencers, Arpeggiators and hosted plugins (live,
  without rebuilding the audio stream), **Wavetable folders** (additional user
  folders scanned recursively for `.wt` and `.wav` generator presets; the bundled
  `assets/wavetables` library is always available), **Language** (`English` by default,
  `Français`), VST3/CLAP duplicates, classification folders and list sorting. The **Patch
  presets** window also supports favorites: each preset row has a star (`☆`/`★`), a
  `Favorites only` filter hides non-favorite presets, and the favorite list is persisted in
  `browser-settings.json`. Changing the language applies immediately to the entire interface
  (labels, tooltips, dialogs, module node and parameter names, error messages) and is saved to
  `browser-settings.json` in the application data folder (`%APPDATA%\AllTogetherPlugin` on
  Windows, `$XDG_CONFIG_HOME/AllTogetherPlugin` or `~/.config/AllTogetherPlugin` on Linux) with
  `"language": "en"` or `"fr"`.
- Plugin nodes with multiple audio buses display each port in a grid with the bus name provided by
  the plugin (or `Output N` / `Input N` otherwise) and automatically grow in width and height to
  remain readable; single-bus plugins keep the usual compact layout. The `Input` and `Output`
  nodes also display their ports in this labeled grid (`Main`, `Sidechain`, `MIDI`).
- For multi-output plugins (Kontakt, HALion Sonic…), an `Outputs N ▾` button in the node header
  hides the output grid and shrinks the node to its compact size; already-connected cables remain
  visible and end at the bottom edge of the node. Clicking `Outputs N ▸` (or the "Show outputs"
  context menu) reopens the grid to edit connections.
- **Stereo outputs to the DAW**: right-click the `Output` (`Sortie`) node (or one of its audio
  input ports) to open its menu and use `Add a stereo output` / `Remove the last stereo output`
  (1 to 32 stereo outputs, saved with the patch, undoable). The host plugin always exposes 32
  stereo output pairs (main stereo + 31 auxiliary stereo pairs = 64 channels) to the DAW; output
  port 1 of the `Output` node feeds the main DAW output and ports 2..32 feed the auxiliary stereo
  pairs in order. Unused pairs stay silent. In REAPER, open the plug-in pin connector (or use
  "Build multichannel routing for output of selected FX") and raise the track channel count to
  route the extra stereo pairs. Removing an output drops the cables connected to the removed
  ports.
- Cables are drawn in front of the nodes, with 60% opacity at rest and 100% when hovered or
  selected.
- **Macro color palette**: 8 vivid hues (electric cyan, bright yellow/orange, neon green, hot pink,
  electric purple, bright blue, coral red, turquoise) in a macro's context menu.
- **Right-click on a cable**: the menu shows connection information (`Output` node and port →
  `Input` node and port, Audio/MIDI type), an adjustable **cable volume** from -60 dB to +12 dB
  (audio cables only, `Reset to 0 dB` button), a **MIDI channel filter** (MIDI cables only: `All
  channels` or a channel from 1 to 16, only events on that channel pass through the cable) and
  cable deletion. The mouse wheel scrolls the MIDI channel list without zooming the graph, even
  when the pointer leaves the menu frame. Gain and MIDI filtering are applied live on the audio
  thread (without recompilation), saved in the patch (v9 format) and undoable through history.
- **Node overlap prevention**: moving a node automatically slides it to the nearest free location
  instead of covering another node; adding a plugin or mixer, expanding an output grid and adding
  stereo outputs to the `Output` node apply the same rule. Patches older than v4 whose nodes
  overlapped are automatically spread out on load.
- **Duplicate a node**: right-click a plugin, mixer or module node → `Duplicate Node (Ctrl+D)`, or
  press `Ctrl+D` on the selected node. The copy receives a unique name, is placed at the nearest
  free location and keeps all settings: live plugin state (new independent instance), mixer lanes
  and settings, module parameters and state. The operation is undoable (`Ctrl+Z` / `Ctrl+Y`) and
  saved with the patch. The `Input` and `Output` nodes cannot be duplicated.
- **Plugin windows always on top**: floating windows of hosted VST3 and CLAP interfaces are
  created with the `WS_EX_TOPMOST` (`HWND_TOPMOST`) style and stay above all other windows,
  including the DAW. Their top-level frame is created on the DAW UI thread and owns the native
  plugin view created on the loader thread, so focusing a hosted plugin window (for example to
  play its internal virtual keyboard) does not make REAPER consider its application inactive.
  Note: when you switch to another application entirely, REAPER's own preference
  `Preferences -> Audio -> Playback -> Close audio device when stopped and application is inactive`
  still closes the audio device while stopped; disable it in REAPER if you want REAPER to keep
  its audio device open while stopped in the background.
- **Adaptive layout**: the editor opens at 1280×800 by default, with a center column guaranteed to
  be at least 360 px wide; the left and right browsers shrink and then collapse to narrow bars when
  the window is smaller, and the top bar, macro strip and footer adapt so they never overlap.
- **Dark palette with cyan and orange accents**: neutral gray surfaces (`#111111`, `#262626`,
  `#292929`, `#353535`), cyan accent `#5cd3ff` (selection, audio cables, LFO curves, active
  controls) and orange `#ffb432` (active tab, envelope, MIDI, selected cables), light gray text.
  The palette is centralized in `plugin/src/theme.rs`.

## Rendering and performance

- The interface is rendered on the GPU with **wgpu**: **Direct3D 12 / Vulkan** on Windows and
  **Vulkan** on Linux. GPU selection is automatic and cross-vendor (AMD, Intel, NVIDIA); the
  `WGPU_BACKEND` environment variable (`dx12`, `vulkan`, `gl`) can force a backend for
  troubleshooting on a specific machine.
- Textures (font atlas, plugin thumbnails) and the per-frame vertex/index buffers live in GPU
  memory (VRAM), with a vsync-paced swap chain. Rendering is single-sample (no MSAA: egui already
  antialiases its own shapes) and undithered, keeping fragment work and GPU usage low. CPU-side
  shape tessellation is parallelized with Rayon.
- **Adaptive 60 fps**: while something is live (animated modulator, mixer meters, macro/host
  parameter automation moving a control, drag/pan/zoom, loading, hosted editor open), the whole
  interface refreshes at **60 fps** on a 60 Hz display. When the editor is idle, frames are only
  produced on input events (hover, click, keyboard, tooltips) and a slow 2 Hz footer CPU/RAM
  refresh, so a static window leaves the GPU almost idle instead of redrawing it 60 times a second.
  Every built-in module card can be collapsed from its header (`▾`/`▸`) to hide its controls and
  animation: collapsed animated modules (LFO, Envelope, Step Sequencer, Audio Sidechain) no longer
  keep the editor in continuous 60 fps refresh, so collapsing them all returns the editor to the
  slow idle refresh and saves GPU resources while the modules keep running on the audio thread.
  The audio thread is unaffected.
- The local patched crates in `vendor/` keep their permissive licenses: `egui-baseview` (MIT, with
  the Windows `wgpu` handle fix and backend selection update) and `gpu-allocator` (MIT/Apache-2.0,
  `windows 0.58` pin needed by `wgpu` 24 when `cpal` also pulls an older `windows`).

## Macros and matrix

- Each patch starts with 8 macros; the `Add a macro`/`Ajouter une macro` button in the macro strip
  adds as many as needed, and right-clicking allows renaming, deleting, changing the color or
  reordering.
- The matrix (`Matrix` button) displays one row per source → parameter assignment and lets you
  edit everything (source, node, parameter, min, max, linear/inverted curve, enable, add/delete),
  with search and grouping by macro or by node. Each source (macro, modulator, MIDI CC or
  aftertouch) can drive
  **up to 16 parameters** (`MAX_ASSIGNMENTS_PER_MACRO` in `crates/host-core/src/macros.rs`); the
  `Add Row`/`Ajouter une ligne` button fills the first available source then moves on to the next and
  creates the row with **no default target parameter** (`Choose parameter…`/`Choisir un paramètre…`):
  the row stays an inert draft until the user picks a parameter in its `Target parameter` dropdown
  (changing the target node resets the parameter to the same empty choice). The loader accepts and
  saves draft rows but never compiles or processes them until a real parameter is chosen, and
  refuses any 17th assignment on the same source. Rows inside a group keep their creation order, so
  editing a source or target (for example adding a second LFO row) never makes existing rows jump
  around.
- **MIDI CC assignments**: the green `Add MIDI CC`/`Ajouter MIDI CC` button creates a row whose
  source is an incoming MIDI controller (CC 1, modulation wheel, by default, then CC 7, 11 and 74);
  the "Source" list of each row also offers the 128 controllers `MIDI CC 0` to `MIDI CC 127`. The
  value of the CC received from the DAW (all channels, last received message) is normalized to
  `0..1`, displayed in the "Current value" row, and driven live by the audio engine (without locks
  or allocation) with the same minimum, maximum, curve and summing as macros and modulators. MIDI
  CC rows are saved with the patch and can be edited in the matrix like the others. The very last
  MIDI CC touched is also displayed in the footer next to the `Parameters` button (`MIDI CC
  <number> = <value>`); other MIDI messages (notes, pitch bend, pressure, program change) never
  replace it.
- **Aftertouch assignments**: the orange `Add Aftertouch`/`Ajouter Aftertouch` button in the Matrix
  toolbar creates a row whose source is incoming MIDI aftertouch: channel pressure (`Aftertouch`)
  by default, then polyphonic key pressure (`Poly Aftertouch`) once channel pressure has 16 rows.
  The "Source" list of each row also offers the `Aftertouch` and `Poly Aftertouch` section right
  after the modulators. Both values received from the DAW (all channels, last received message)
  are normalized to `0..1`, shown in the "Current value" row, and driven live by the audio engine
  (without locks or allocation) with the same minimum, maximum, curve and summing as macros and
  MIDI CCs; aftertouch rows are saved with the patch. The last touched aftertouch is displayed in
  the footer next to the MIDI CC readout (`Aftertouch = <value>` or `Poly AT <key> = <value>`);
  other MIDI messages (notes, CCs, pitch bend, program change) never replace it.
- **Keyboard editing**: clickable numeric values (matrix Minimum/Maximum, MIDI Splitter rule
  bounds and velocities, audio cable volume) can also be edited from the keyboard: click the value,
  type the number then press `Enter` (or click elsewhere to confirm). Up/Down arrows adjust the
  value while editing. Input works in REAPER and Ableton Live on Windows: the low-level keyboard
  hook recognizes the plugin container when Ableton keeps focus on its own window, and egui-baseview's
  `windows_keyboard_workaround` focus workaround gives keyboard focus back to the editor while an
  egui field is active (no `Options.txt` file is required).
- Learn mode (`L`) creates an assignment by clicking a macro then touching a plugin parameter (the
  hosted plugin's interface, the parameter browser on the right, or a parameter in its own
  interface): all automatable parameters exposed by the plugin are recognized, not just the first
  32. Learn mode is one-shot: after a successful assignment it switches itself off automatically,
  while keeping the last armed source for the next Learn activation.
- **Learn MIDI CC** (green button next to `Learn`, also in the Matrix toolbar) creates an assignment
  from the **last MIDI CC touched** (the one shown in the footer) to the next parameter touched or
  clicked in the parameter browser — including a parameter from the `Recent Touched` list. Like
  Learn it is one-shot: the green button switches itself off as soon as the `Recent Touched`
  parameter is assigned. If no CC has been received yet, it asks to touch a MIDI CC first.
- **Learn Aftertouch** (orange button in the Matrix toolbar) creates an assignment from the **last
  aftertouch touched** (channel or polyphonic, shown in the footer) to the next parameter touched
  or clicked in the parameter browser - including a parameter from the `Recent Touched` list. Like
  Learn it is one-shot: the orange button switches itself off as soon as the assignment succeeds.
  If no aftertouch has been received yet, it asks to touch the aftertouch first. Learn, Learn MIDI
  CC and Learn Aftertouch are mutually exclusive.
- A **parameter browser** on the right (collapsible to a narrow bar, adjustable width) lists the
  automatable parameters exposed by the **node selected in the graph** (click a node in the canvas
  to change the list; MIDI CC, hidden, read-only, bypass or non-automatable parameters are
  excluded). It offers the same rounded search as the plugin browser (without a separate square
  button), a filter by assignment state (all / assigned / unassigned) spaced from the "selected
  node" text, a collapsible header, the parameter count and a `+` button (or a click on the row in
  `L` mode) to assign a parameter directly to the armed macro.
- **Recent Touched / LastTouched**: parameters touched in a hosted plugin's interface or on a
  built-in module's controls are remembered (last 8, no duplicates). The `Recent Touched` category
  appears first in the parameter browser, from most recent to oldest, and the last touched parameter
  is highlighted (orange background and border).
- **DAW automation pool limit**: the plugin exposes a fixed pool of **16 parameters**
  (`Macro 1` to `Macro 16`, constant `MACRO_POOL_COUNT` in `crates/host-core/src/macros.rs`). The
  first 16 macros of the patch are automatable from the DAW; macros beyond 16 work in the interface
  and the audio engine, but are not exposed as DAW automation parameters.
- If several assignments target the same parameter, their contributions (each within `[min, max]`)
  are added together and the result is clamped to `0..=1`.
- A row whose target node or parameter has disappeared remains in the matrix with the mention
  "missing target".

## Built-in modules (milestone 14)

The browser shows a **Modules** category at the top of the list (before manufacturers). Each module
is added to the graph by double-click or drag-and-drop, connects with the same audio (blue) and MIDI
(orange) ports as plugins, and exposes its real parameters to macros, the matrix, the parameter
browser (as well as the DAW's 32 generic parameters P1..P32), learn mode and project saving.

- **LFO**: compact vertical panel on a uniform gray background, without a `Per-Voice` control:
  - `Waveform` dropdown first, with seven shapes: classic shapes (sine, triangle, rising saw,
    falling saw, square/pulse) and extended shapes (Sample & Hold, smooth random/noise);
  - **animated waveform display**: bright trace, translucent fill, playhead with a triangle,
    glowing trail behind the current phase and a pulsing dot following the instantaneous value;
    refreshed continuously at 60 fps with the rest of the interface;
  - four mode icon buttons: free frequency in Hz, tempo sync, dotted and triplets; tempo mode
    displays the division in a dropdown (from 1 bar to 1/64, with dotted and triplet variants:
    `1/32`, `1/64`, `1/32.`, `1/64.`, `1/32T`, `1/64T`);
  - adjustable horizontal rows `Amount` and `Phase`, `Polarity` dropdown (`Negative`, `Centered`,
    `Positive`: modulation moving only below the centre, around it both ways, or only above it;
    the waveform display follows the chosen direction and Amount) and `Note Retrigger` button.
- **ADSR envelope**: adjustable attack, decay, sustain, release and curves, triggered by MIDI notes
  on its input; the node displays the curve and current level.
- **Step sequencer**: modulator producing a `0..1` value usable in the matrix, with the same
  LFO-style rate controls and hot-pink accent as macro color 4:
  - four timing mode buttons (free frequency in Hz, tempo sync, dotted, triplet); tempo modes show
    a filtered `Rate` dropdown (19 divisions, from 1 bar to `1/64` with dotted and triplet
    variants; `1/16` synced by default), while free mode shows a `Frequency` slider;
  - `Direction` dropdown (`Forward`, `Reverse`, `Ping-Pong`, `Random`) beside the timing buttons;
  - rotary buttons `Steps` (1 to 64 steps), `Smooth` (0 to 100%: linear transition between two steps
    over the chosen fraction of the step) and `Amount` (0 to 100%);
  - large **8-bar-per-page editor**: click or drag to draw each step's value, double-click to
    return to the default pattern. Increasing `Steps` activates pages (up to 8 pages for 64 steps)
    with previous/next buttons and a `Page P/N` indicator; the current step is outlined in white
    and the active bar is illuminated; footer `Step N/M`;
  - playback locked to the transport position in tempo modes (re-sync on jumps/loops), free-running
    mode when stopped or in free frequency mode, reset on `Panic MIDI`/playback stop, no lock or
    allocation on the audio thread (pattern stored in fixed-size atomics).
- **Audio Sidechain**: tracks the level of an external audio input (DAW `Sidechain` bus, main
  input) or an internal one (output of a plugin or module) and produces a `0..1` modulation usable
  in the matrix. Stereo input, no audio output (detection/side-effect node); parameters Attack
  (0.5 ms to 500 ms), Release (5 ms to 5 s), Input Gain (-60 to +24 dB) and Detection (Peak or
  RMS); real-time level display in the node.
- **Filter**: same vertical layout as the LFO on a gray background: **Type** dropdown grouped by
  family, **frequency response display** (magnitude curve computed live from the model, cutoff,
  resonance and character settings, with a cutoff marker; it follows the live modulated values, so
  an assigned LFO/envelope/macro visibly sweeps the curve and cutoff marker), horizontal rows `Cutoff` and `Resonance`
  (keyboard input, `Shift` + drag for fine adjustment, double-click for default), then
  model-specific controls:
  - **Standards (12 / 24 dB)**: low-pass, high-pass, band-pass, notch, **Analog** (classic warmth,
    gentle saturation + `Drive`), **Dirty** (aggressive grit and pronounced saturation with
    `Drive`), **Ladder** (Moog-inspired 4-pole, expressive resonance and possible self-oscillation,
    `Drive`), **Digital** (precise/cutting response depending on resonance);
  - **Multimodes / morphing**: **Notch Blend** (low-pass + high-pass forming a notch at the center,
    depth adjustable via `Notch blend`, 12/24 dB slope), **BPN** (continuous band-pass → peak →
    notch morphing via `BP / Peak / Notch`);
  - **Character & modeling**: **Diode** (TB-303 style with `Low shelf` or `Low cut` variant,
    saturated resonance and `Drive`), **Formant** (`A-O-I-E` or `A-I-U-O` vowels, interactive **XY**
    pad on the display for vowel morphing and spread, plus `Transpose`), **Comb** (short delay with
    feedback/resonance, `Mix` and stereo `Spread`), **Phaser** (4 or 8 stages with feedback,
    `Positive`/`Negative` variants, `Mix` and `Spread`), **Spectral / Custom** (four logarithmically
    spaced resonant bands, shape/tilt and spread drawn by the XY pad on the display, `Transpose`
    and `Mix`);
  - smoothed and modulatable parameters.
- **Utility**: panel inspired by Ableton Live's Utility, in two columns `Input` and `Output`
  separated by a vertical divider:
  - **input**: independent phase buttons `Ø L` and `Ø R`, channel mode (`Stereo`, `Left`, `Right`,
    `Swap`), stereo width `Width` (0 to 200%, 100% by default; 0% = mono, 200% = left/right
    difference out of phase), `Mono` button, `Bass Mono` (low frequencies brought to the center),
    adjustable frequency from 50 to 500 Hz (`120 Hz` by default, keyboard input, drag, double-click)
    and `Audition` button (listen only to the low band to adjust the frequency);
  - **output**: `Gain` (-60 to +12 dB, 0 dB by default), `Balance` (display `C`, `L 40`, `R 40`),
    `Mute`, and `DC` filter (removes continuous offsets and subsonic frequencies);
  - allocation-free, lock-free stereo processing, preallocated-state low-pass bass extraction filter
    and DC filter; v10 and earlier projects keep their old phase-inversion setting by applying it to
    both channels.
- **MIDI Channel Selector**: header monitor shows the last received MIDI channel; Filter / Remap
  mode buttons switch between a filter view (allowed-channel summary, All / None shortcuts and an
  8x2 grid of channels 1 to 16) and a remap view (From / To channel dropdowns with a chevron).
- **MIDI Splitter**: 1 input and up to 4 visible outputs (colored note-range bar, live input note
  and velocity monitor; each output has an editable name that defaults to "Output", note range with
  note names, velocity range separated by a chevron, Notes / CC / PB message toggles and a channel
  dropdown with an All-channels shortcut). The "+ Add an output" button reveals the next output up
  to 4, each row has a small × button to remove its output (the last remaining output cannot be
  removed), and the "Unrouted notes" dropdown either ignores unmatched events or sends them to MIDI
  output 5 (rest output). A NoteOff always follows the output of its NoteOn even if the rules change
  while the note is held.
- **Transpose / velocity**: transposition in semitones and octaves, note limits and velocity curve.
- **Arpeggiator**: MIDI module (1 input, 1 output), wide panel inspired by RandARP on a gray
  background:
  - **left column**: `Rate` dropdown (from `8/1` to `1/128`), `Type` (`Normal`, `Dotted`,
    `Triplet`), `Note Order` (18 modes: `As Played`, `Up`, `Down`, `Up->Down`, `Up->Down 2`,
    `Up->Down Oct`, `Up-><-Down`, `Up-><-Down Oct`, `Down->Up`, `Down->Up 2`, `Down->Up Oct`,
    `Down-><-Up`, `Down-><-Up Oct`, `Xross`, `Random`, `Random Once`, `Random Oct`,
    `Random Oct Once`), `Octave Order` (8 modes: `Up`, `Down`, `Up->Down`, `Up->Down 2`, `Down->Up`,
    `Down->Up 2`, `Random`, `Random Once`) and `Velocity Mode` (`As Played`, `First`, `Last`,
    `Highest`, `Lowest`, `Average`, `Fixed`);
  - **rotary buttons**: `Speed` (0.25x to 4x; at 1.00x the step is synced to the DAW grid, other
    values enable free mode), `Octaves` (1 to 5), `Velocity` (-100% to +100%), `Gate` (1% to 200%),
    `Shift` (-50% to +50%), `Swing` (0 to 100%), `Note Prob.` (0 to 100%), plus five `Random`
    buttons under the corresponding parameters: `Oct. random` (0 to 4 octaves added), `Vel. random`,
    `Gate random`, `Shift random` and `Swing random` (0 to 100%);
  - **bottom row**: `Velocity Fixed` (0 to 127), `Transpose` (-36 to +36 semitones), `Rest` (0 to
    16 silent steps after each cycle), `Restart` (restarts the sequence when notes change) and
    `Latch` (holds the chord after release, a new chord replaces the old one) checkboxes;
  - **MIDI behavior**: reads held chords, syncs to DAW position and tempo (quantized grid; re-syncs
    on loops/transport jumps), no note before triggering, `legato` overlap if `Gate` > 100%, swing
    delay applied to odd steps (with note shortening), repeated notes ended before being played
    again, note-offs guaranteed on release, pattern change, playback stop and `Panic MIDI`, and
    untouched pass-through of CC / pitch bend / pressure / program changes;
  - keyboard input (single click), drag, `Shift` + drag in 1% steps and double-click for default on
    rotary buttons and the `Velocity Fixed`, `Transpose`, `Rest` fields;
  - no lock or allocation on the audio thread (sequence, permutations and active notes live in
    fixed-size arrays).
- **Wavetable generator** (first **Generator** module): polyphonic wavetable synth with a MIDI
  input and a stereo audio output, arranged vertically on its card:
  - **top storey**: `Pitch` (-24 to +24 semitones), `Octave` (-4 to +4), `Level` (0 to 100%) and
    `Pan` (L/C/R);
  - **middle storey**: wavetable selector with chevron previous/next buttons and a searchable
    dropdown with collapsible folder headers (`Basic`, `Generated`, `Oneshot`, `Rhythmic`,
    `Sampled`, `Scripted`, `Waldorf` plus user folders; all folders start collapsed, toggling a
    folder keeps the dropdown open, and its solid scrollbar is flush with the right edge). Each
    entry has a favorite star (`☆`/`★`) and the dropdown offers a `Favorites only` filter;
    favorites are saved in `browser-settings.json`. A **3D waterfall wavetable view** on a dark
    backdrop shows 40 thin wireframe curves in the module theme color stacked back-to-front
    (frame 1 at the bottom, largest and most opaque, later frames receding upwards, shrinking,
    shifting right and fading) with the current frame highlighted on top in a brighter shade, an
    enlarged `WT Pos` slider (0 to 100%, morphs between frames; its left edge is widened toward
    the label and the label shares the `Amplitude` header's left alignment) and a `Folders...`
    button that adds user wavetable folders to the Settings list; supports `.wt` (`vawt`
    int16/float32) and `.wav` (RIFF PCM 16/24/32-bit and float 32/64-bit, mono, with frame size
    from `smpl` / `srge` / `clm ` or inferred);
  - **bottom storey**: `Unison` (`Voices` 1 to 16, `Detune` 0 to 100%), `Phase` (0 to 360°) and
    `Phase spread` (0 to 100%) with enlarged knobs and larger label text;
  - **fourth storey — Amplitude/VCA**: `Amplitude` graph (filled envelope curve in the Wavetable
    color) with `D`/`A` envelope mode buttons (Digital = linear segments, Analog = exponential
    segments) and vertical sliders `A`, `D`, `S`, `R` (Attack, Decay, Release 1 ms to 10 s
    logarithmic, Sustain 0 to 100%), plus the `AMP` group with `Vel` (velocity sensitivity 0 to
    100%) and `Gain` (-60 to +12 dB); each slider has an editable value box underneath (click to
    type a value with the keyboard, Enter commits, Escape cancels, double click resets). Every
    editable value in the Wavetable card (knob values, selector text, `WT Pos` and amplitude
    value boxes) uses the same light-gray text color and Body font size as the wavetable dropdown
    list; labels, controls and sliders follow the module theme color;
  - **theme color swatches**: the bottom row of the Wavetable card offers the 8 macro color
    palette swatches; clicking one recolors the whole module (labels, controls, graph, selector,
    sliders and wireframe) and is saved with the patch (`theme_color` on the module state), while
    clicking the selected swatch again restores the default crimson accent;
  - **audio engine**: polyphonic voices (up to 24 notes, each with up to 16 detuned unison
    oscillators spread in stereo), per-voice VCA ADSR envelope (Attack -> Decay -> Sustain ->
    Release from the current level when the key is released, with Digital/Analog modes), velocity
    sensitivity, amp gain, linear interpolation in phase and between wavetable frames, pitch bend,
    note-off / CC 123 / all-notes-off handling, no allocation, lock or log on the audio thread;
    selecting another wavetable rebuilds the processor off the audio thread and swaps it atomically;
  - every parameter (pitch, octave, level, pan, wavetable position, unison voices/detune, phase,
    phase spread, amp attack/decay/sustain/release, velocity sensitivity, amp gain and EG mode) is
    exposed to macros, LFO/envelope/step-sequencer/Audio Sidechain modulators, MIDI CC, aftertouch,
    Learn / Learn MIDI CC / Learn Aftertouch, the matrix and the DAW generic parameters; the
    selected wavetable key is saved with the patch;
  - **automatic DAW MIDI fallback**: built-in modules with a MIDI input (Wavetable, FM Synth, ADSR Envelope,
    LFO retrigger, Arpeggiator, MIDI processors…) receive the DAW MIDI stream from the Input node
    when they have no explicit incoming MIDI cable, so a Wavetable or an ADSR assigned to its
    Level triggers immediately; explicit MIDI connections still override the fallback fully.
- **Oscillator** (Generator; 2-channel audio input for FM/PM, stereo audio output, MIDI input):
  monophonic wavetable-based oscillator with four waveforms — `Sine`, `Triangle`, `Saw` and
  `Square` — stored as single-cycle wavetable frames sampled with linear interpolation. The card
  shows a waveform dropdown, an animated one-cycle display with a moving phase marker smoothly
  extrapolated at 60 fps in UI time from the oscillator frequency reported each audio block (gently
  phase-locked to the audio phase, so it never steps or glitches), `Pitch`
  (-24 to +24 semitones), `Glide` (portamento time between legato notes, 0 to 2 s), `Bend`
  (pitch-bend range, 0 to 24 semitones), `FM Depth` (0 to 100%), `Level`, `Pan` and the `Mode`
  button toggling `Phase (PM)` / `Frequency (FM)`. Last-note-priority mono voice with a short
  anti-click attack/release, MIDI pitch bend, CC 120/123 panic. The audio input is an audio-rate
  modulator: in PM mode it offsets the wavetable read phase (up to ±2 cycles at full depth), in FM
  mode it scales the instantaneous frequency around the base pitch (up to ±4× at full depth).
- **FM Synth** (Generator; stereo audio output, MIDI input): polyphonic 4-operator frequency-modulation synthesizer (up to 16 voices) with 8 preset routing algorithms plus a custom routing matrix, per-operator waveforms/ratio/fine/level/enable and ADSR envelopes, a global Amplitude/VCA stage, OP4 self-feedback and a gold-accented card (360x1120):
  - **top row**: `Pitch` (-24 to +24 semitones), `Octave` (-4 to +4), `Level` (0-100%) and `Pan` (L/C/R);
  - **algorithm selector + routing diagram**: `Alg 1` ... `Alg 8` preset dropdown plus `Custom` and a dark diagram showing the four operators (`OP1`..`OP4`) placed by depth from the carriers, modulator arrows, carrier output arrows and the `FB: OP4` feedback marker. The preset algorithms cover a four-level stack (4->3->2->1), stack with branch, twin stack, crossed twin stack, three-modulator fan, stack plus pure sine carrier, shared modulator and dual-modulator carriers. `Custom` replaces the diagram with an interactive routing matrix: rows `OP1`..`OP4`, columns `→1`..`→4` (which operator each row modulates), `OUT` (carrier/output toggle) and `ON`/`OFF` (operator enable); connections that would create a cycle are refused with a toast, self-modulation is disabled in the matrix (use `Feedback` on OP4), and the default custom routing is 4->3->2->1 with OP1 as carrier;
  - **global row**: `Bend` (pitch-bend range 0-24 semitones) and `Feedback` (OP4 self-feedback 0-100%);
  - **operator editor**: `OP1`..`OP4` selector tabs (click to edit one operator), an `A`/`W` source toggle (`A` = Analog waveforms, `W` = Wavetable); in `A` mode a `Wave` dropdown offers 32 operator waveforms (`Sine`, `Parabol`, `Triangle`, `Square`, `Sawtooth`, `Soft Square`, `Soft Tristate`, `Short Tristate`, `PWM Ramp Mod`, `1+3+5 Square`, `1+2+3 Saw`, `1+2`..`1+8`, `2nd`/`3rd`/`4th`/`5th`/`6th`/`8th`/`10th Formant`, `TX Wave 2`..`TX Wave 8`; precomputed as normalized, zero-mean 2048-sample wavetables read with linear interpolation, and used for both carriers and modulators), an `Enable` toggle to disable the operator (works in every algorithm), and a **waveform preview** directly below the dropdown showing the selected operator waveform (dimmed with `OFF` when disabled); in `W` mode the dropdown is replaced by the full Wavetable module selector (previous/next chevrons, searchable dropdown with folders and favorites, `Folders...` button), a `WT Pos` knob selects the frame used by the operator, and the preview displays only the frame at that position and redraws as `WT Pos` moves (each operator saves its own wavetable); then `Ratio` (0.25x to 16x, logarithmic and continuous so integer and inharmonic ratios are both available), `Fine` (-100 to +100 cents) and `Level` (0-100%; output level for carriers, modulation index up to 4 rad for modulators), followed by the selected operator's `A`/`D`/`S`/`R` envelope graph, `D`/`A` (Digital/Analog) mode buttons and vertical sliders with editable value boxes;
  - **global Amplitude/VCA stage**: same layout as the Oscillator amplitude stage - `Amplitude` envelope graph, `D`/`A` (Digital/Analog) mode buttons, vertical sliders `A`, `D`, `S`, `R`, `Vel` (velocity sensitivity 0-100%) and `Gain` (-60 to +12 dB), each with an editable value box;
  - **theme color swatches**: the bottom row offers the 8 macro palette swatches, recoloring the whole FM Synth card (labels, knobs, diagram, custom matrix, waveform preview, graphs, sliders, tabs) and saved with the patch (`theme_color`); clicking the selected swatch restores the default gold accent;
  - **defaults**: Custom algorithm (4->3->2->1 routing matrix, OP1 to output), operator ratios 1.00x / 2.00x / 1.00x / 3.00x, operator levels 100% / 45% / 30% / 20%, operator Attack 5 ms, Decay 250 ms, Sustain 70%, Release 200 ms, global Amplitude Attack 5 ms, Decay 250 ms, Sustain 100%, Release 200 ms, Feedback 15%, Velocity 50%, Gain 0 dB, Level 75%, Pan C, Digital envelopes; custom routing defaults to 4->3->2->1 with OP1 to output and all operators enabled;
  - **audio engine**: 16-voice polyphony (oldest/quietest voice stolen beyond), each voice runs four waveform operators (default `Sine`, selectable per operator, each individually disableable) evaluated in topological order (preset or acyclic custom routing) with per-operator ADSR envelopes (linear Digital or exponential Analog, Attack/Decay/Release 1 ms to 10 s, Sustain 0-100%) and a global VCA ADSR envelope, modulation index `level * 4 rad` (carrier sum scaled by `1/sqrt(enabled_carrier_count)`), OP4 feedback up to 1.5 rad, pitch bend, velocity sensitivity, global level and gain, constant-power pan, note-off / CC 120 / 123 all-notes-off handling, no allocation, lock, I/O or log on the audio thread; the 32 waveform frames are precomputed once off the audio thread and the per-operator wavetables are loaded on the loader thread then swapped atomically; all 67 parameters are exposed to macros, modulators, MIDI CC, aftertouch, Learn and the matrix and saved with the patch; the first 32 exposed slots across the graph are also mapped to the DAW generic parameters P1..P32.
- **Sampler** (Generator; stereo audio input for recording, stereo output, MIDI input):
  - **8 sample slots**: the `Sample 1`…`Sample 8` dropdown selects the active slot; `Load...`
    and `Rec`/`Stop` target that slot, and the waveform/status display the selected slot. The
    `Sample playback` dropdown plays it as `Single` (selected slot only), `Round robin` (cycles
    through the loaded slots) or `Random` (picks a loaded slot for every note). All 8 slots are
    loaded off the audio thread and saved with the patch (`samples` on the module state; older
    single-`sample` patches migrate to slot 1).
  - `Load...` opens an audio file picker supporting **WAV** (PCM 8/16/24/32-bit, IEEE float
    32/64-bit), **MP3**, **FLAC**, **Ogg Vorbis** and **AIFF/AIFF-C** (decoded with the pure-Rust
    Symphonia library, MPL-2.0; mono is duplicated to stereo, the paths are saved in the patch) and
    `Rec`/`Stop` records the incoming
    audio bus (up to 12 s, stereo) into a WAV take in `%APPDATA%\AllTogetherPlugin\recordings`
    that is loaded into the selected sample slot; the waveform overview shows the stereo envelope,
    a position playhead, playback start/end markers and (in Loop mode) the shaded loop zone, with
    file name, duration, sample rate and a `● REC` readout.
  - Playback: `Play` dropdown `One-shot` / `Loop` / `ADSR`; `Direction` dropdown `Forward`,
    `Reverse` (backward loop/one-shot), `Ping-pong` (bouncing loop); `Voices` dropdown
    `Polyphonic` (MIDI notes, up to 8 voices) or `Monophonic` (free-running single voice that
    starts without MIDI and retriggers on note-on). In `Loop`, note-off stops the voice with the
    anti-click fade in both polyphonic and monophonic modes; `One-shot` plays the region to its
    end; `ADSR` plays once and shapes the amplitude with the Attack/Decay/Sustain/Release knobs
    (note-off starts the Release stage). `Root` sets the MIDI root note and is displayed as a
    note name with octave (default `C4` = MIDI 60 = sample pitch; `D3`, `F#3`, `Bb2` or a numeric
    MIDI note can be typed); MIDI pitch bend applies ±2 semitones. Defaults when adding or loading
    a sample stay `Pitch +0`, `Finetune +0 ct`, `Varispeed 1.00x`, `Root C4`, `Level 80 %`,
    `Pan C`, `Time 1.00x`, `Start 0 %`, `End 100 %`, `Loop A 0 %`, `Loop B 100 %`, `Glide 50 ms`.
  - **Playback and loop zones**: `Start` and `End` (0–100 %) restrict the played region in
    one-shot, ADSR and loop modes; in Loop mode `Loop A` and `Loop B` set the loop zone inside the
    played region (the waveform shades the loop zone). Bounds and loop zone are applied per voice
    and per sample slot, so samples of different lengths each map 0–100 % to their own duration.
  - **Crossfade (anti-click)**: the `XFade` knob (0–200 ms, default 5 ms) applies a smooth fade-in
    at note-on, a fade-out before the end of one-shots/ADSR, a crossfade loop overlap at the loop
    boundary (forward and reverse) and the note-off release fade. It works in normal and Signalsmith
    Stretch playback and never allocates on the audio thread.
  - **ADSR envelope**: `Attack`, `Decay`, `Sustain` and `Release` (defaults 5 ms, 100 ms, 100 %,
    50 ms) drive the `ADSR` play mode; attack/decay/sustain shape the held note and note-off starts
    the release from the current level to silence.
  - **Monophonic glide**: in `Monophonic` voice mode the `Glide` dropdown offers `Glide Off`
    and `Glide On` (`Glide On` glides the pitch only when the new note overlaps a still-held note;
    detached notes retrigger at their pitch); the `Glide` knob sets the glide time from 0 to 2 s.
    Glide is smooth per sample in normal mode and per block in Signalsmith Stretch mode. On a
    monophonic note change without glide, the old voice fades out while the new voice fades in
    (crossfade) so the transition has no click.
  - Independent tuning: `Pitch` (-24 to +24 semitones), `Finetune` (-100 to +100 cents),
    `Varispeed` (0.25× to 4×) and `Level`/`Pan`.
  - **Signalsmith Stretch** (MIT crate `signalsmith-stretch`): the `Timestretch` toggle switches
    playback to a per-voice Signalsmith Stretch engine, with `Time` stretching the sample from
    0.25× to 4× without changing pitch, and `Pitch`/`Finetune`/MIDI transposition applied as a
    pure pitch shift that keeps the duration. In this mode `Varispeed` changes reading speed
    without altering pitch (in normal mode it is a tape-style speed change). All Stretch engines
    and scratch buffers are preallocated off the audio thread; the audio thread performs no
    allocation, lock, I/O or logging.
- **Granular** (Generator; stereo audio input for recording, stereo output, **MIDI input**):
  a real-time **MIDI granular synthesizer** (not a free-running reader) using the same
  `Load...`/`Rec` sample workflow and waveform overview with a position playhead. Loaded or
  recorded audio is cut into Hann-windowed micro-grains placed around a scanning position, and
  **MIDI notes drive the cloud**: a held note starts spawning grains immediately and keeps its
  own grain stream at the `Grain rate`, pitched relative to `Root note` (default `C3`; plus
  `Pitch`, MIDI pitch bend ±2 semitones and `Pitch random`), shaped by the per-note
  **Amplitude Envelope** (`Amp attack` / `Amp decay` / `Amp sustain` / `Amp release`),
  scaled by MIDI velocity according to the `Velocity` sensitivity (100 % gives 0.2× to 1×
  gain for velocity 0.2 to 1.0; 0 % ignores velocity), up to 8 simultaneous notes (oldest note
  stolen beyond); note-off stops spawning and the running grains fade through the release stage
  and their Hann window with no click. Without a held MIDI note the module is silent; like the
  other modules with a MIDI input it receives the DAW MIDI stream from the Input node
  automatically when no explicit MIDI cable is connected. CC 120/123 panic stops all notes and
  grains.
  - **Layout and defaults**: row 1 `Position` 30.00, `Scan speed` 0.00, `Grain size` 90.00
    (ms), `Grain rate` 45.00 (Hz), `Pan` 0.00 next to `Pitch` 0.00 (st); row 2 the random
    group `Position Random` 15.00 (%), `Pitch random` 0.08 (st), `Reverse Random` 0.00 (%),
    `Stereo Random` 65.00 (%), then `Level` 85.00 (%) and `Root note` `C3`; row 3
    `Velocity` 70.00 (%), `Width` 100.00 (%), `Loop start` 0.00 (%), `Loop end` 100 (%);
    row 4 `Phase align` OFF, `Warm start` OFF and `Grain sync` `1/8`; bottom section
    **AMPLITUDE ENVELOPE** with `Amp attack` 15.00 (ms), `Amp decay` 500 (ms), `Amp sustain`
    75.00 (%), `Amp release` 650 (ms). Knob titles sit above the knobs and live values below
    them; the two switches display `OFF`/`ON` and the sync mode is a dropdown.
  - **Playback and grain shape**: `Position` (0–100 % of the loop region), `Scan speed`
    (-4 to +4 region lengths per second, negative scans backwards), `Grain size` (5–500 ms),
    `Grain rate` (0.5–60 free-running grains/s per note), `Pitch` (-24 to +24 semitones),
    `Reverse Random` (probability that each grain plays backwards), `Pan` and `Level`.
  - **Stochastic random group and loop region**: `Position Random` spreads each grain around
    the playhead, `Pitch random` detunes each grain up to ±12 semitones, `Stereo Random` pans
    each grain randomly, `Reverse Random` sets the backwards probability, and
    `Loop start`/`Loop end` restrict the scanned and played region (the read position wraps
    inside the loop region).
  - **Velocity and Width**: `Velocity` sets the MIDI velocity sensitivity (0 % = constant
    level, 100 % = full 0.2–1.0 range); `Width` is a mid/side stereo expander from 0 % (mono)
    through 100 % (normal) to 200 % (wide, side signal doubled).
  - **Amplitude Envelope**: `Amp attack` (1–5000 ms), `Amp decay` (1–5000 ms), `Amp sustain`
    (0–100 %) and `Amp release` (1–5000 ms) shape each MIDI note; the envelope is applied per
    sample to every grain of the note, and during the release stage the note keeps spawning
    grains at its normal grain rate while the envelope ramps down to silence over the configured
    release time.
  - **Root note, Phase align, Warm start and Grain sync**: `Root note` is the MIDI note that
    plays the sample at its original pitch (note name with octave); `Phase align` snaps grain
    start positions to the root-note cycle so overlapping grains stay in phase; `Warm start`
    pre-rolls a full cloud of grains on note-on instead of starting with a single grain;
    `Grain sync` (`Free`, `1/1`, `1/2`, `1/4`, `1/8`, `1/16`, `1/32`, `1/8T`,
    `1/16T`) aligns a grain trigger to the selected tempo division while `Grain rate` keeps
    driving the free-running grain density.
  - Up to 192 grains are summed per block from a fixed-size pool (no allocation on the audio
    thread), with overlap- and polyphony-compensated amplitude and sanitized output. Patching
    older than version 16 migrates the former Granular Freeze to Scan speed 0 and resets the
    repurposed Phase align/Warm start controls; version 17 appends Velocity, Width and the
    Amplitude Envelope parameters with their defaults.
- **Matrix**: the "Source" column lists macros, modulators (LFO, envelopes, step sequencer, Audio
  Sidechain), the two aftertouch sources (`Aftertouch`, `Poly Aftertouch`) and the 128 sources
  `MIDI CC 0` to `MIDI CC 127`; learn mode lets you arm a macro or
  modulator (selector in the parameter browser or click on a macro) then touch a target parameter,
  and switches itself off once the assignment succeeds.
- **Collapsible module cards**: every built-in module (LFO, Envelope, Step Sequencer, Audio
  Sidechain, Filter, Utility, Mid/Side Splitter, MIDI Channel Selector, MIDI Splitter, MIDI
  Transpose/Velocity, Arpeggiator, Wavetable, Oscillator, Sampler, Granular) has a `▾`/`▸` button in its header. Expanded Oscillator, Sampler and Granular cards also keep the 60 fps repaint as long as they are visible (phase marker, playhead). A collapsed card shrinks to
  its header and ports, hides all its controls and animated displays, and skips their painting and
  computation; expanding it moves the card to the nearest free spot if needed so cards never
  overlap. Module audio/MIDI processing and modulation are unaffected.
- **Uniform gray background**: all built-in modules use the global theme gray (`PANEL_BG`) instead
  of the black well, with light gray display areas (`CONTROL_BG`).
- **Assignment visualization in the graph**: a module parameter assigned to a macro or modulator
  displays an outline/ring in the source color, one dot per source, a marker for the current
  modulated value on rotary buttons and a moving fill/marker inside horizontal value rows; the
  Filter response display also animates with the modulated cutoff/resonance/character settings; the
  tooltip shows the source(s) ("Assigned to: …"). Every Matrix assignment is also drawn in the
  graph as a **purple modulation cable** using macro palette **Color 5** (`#9b5cff`) at **40 %
  opacity** for macros and modulators; **MIDI CC assignments are drawn as green cables** starting
  from a dedicated **green connector on the right side of the `Input` node** (`Audio + MIDI from
  DAW`); **aftertouch assignments are drawn as orange cables** starting from that same green
  connector, with one distinct cable per aftertouch source (channel pressure or polyphonic key
  pressure). **Source and target connectors are always visible**, even without any assignment:
  each macro knob has a purple source connector on its right side, each modulator module has a
  source connector on its right side, the `Input` node has its green incoming MIDI (CC and
  aftertouch) source connector on its right side, and every targetable plugin/module node has a
  target connector on its **left side**. Modulation cables can be **created directly in the graph
  by dragging from a source connector to a target connector** (or the reverse direction, including
  from a canvas target back to a macro knob or the green `Input` MIDI CC connector, which starts a
  draft assignment on CC 1 — modulation wheel — by default); aftertouch rows are added with `Add
  Aftertouch`, `Learn Aftertouch` or the row's "Source" list.
  Dropping on a new source/node pair creates a draft assignment and opens the same dialog as
  right-clicking a modulation cable, where the target parameter and settings are chosen; rows
  sharing a source and target node are merged on one cable, and **all MIDI CC assignments
  targeting the same node share its single green MIDI CC cable** (channel and polyphonic
  aftertouch each keep their own orange cable). **Right-clicking a cable** opens
  the same fields as the Matrix row (source, target node, target parameter, minimum, maximum,
  curve, current value, enabled, delete). Source and target node are displayed there but
  **locked** (change them in the Matrix); the parameter and its settings remain editable, and when
  several parameters are assigned on that cable — including several different MIDI CCs assigned
  to the same node — a `◀ Page X / N ▶` pager lets you cycle through them, showing each page's
  own source (for example `MIDI CC 74` then `MIDI CC 1`).
- **Editing module values**:
  - a **single click** on a rotary button, a value or an `Amount`/`Phase`/`Frequency` row opens a
    keyboard input field (the displayed value is selected; `Enter` or a click elsewhere confirms,
    `Esc` cancels); displayed units are accepted (`%`, `Hz`/`kHz`, `s`/`ms`, `dB`, semitones,
    octaves, MIDI note, MIDI channel, comma or decimal point);
  - **mouse drag** adjusts the value normally; **`Shift` + drag** fine-tunes in exact **1%** steps
    (one step every 4 px of movement, in both directions);
  - **double-click** on a value or rotary button resets the parameter to its default value;
  - the MIDI Splitter numeric fields already accept keyboard input, and double-clicking resets
    their bounds to default.
- **Transport**: the DAW's tempo, time signature, position and play/stop state are passed to modules
  and hosted plugins (VST3 processing context, CLAP transport event).
- **Saving**: **v12** patch format (`module` nodes, parameters, selector channels, splitter rules,
  modulator, MIDI CC and aftertouch assignments, sequencer and arpeggiator steps, Output node
  stereo output count); v6 to v11 projects remain compatible, their LFO waveforms/divisions and
  filter types are converted automatically, and their
  old filter and Utility parameters receive default or migrated values (stereo phase inversion to
  `Ø L` + `Ø R`).

## Sidechain with the DAW

- The host plugin exposes a stereo auxiliary input bus named `Sidechain` (channels 3/4 on the REAPER
  side, via the plugin's I/O / pin connector button).
- In the graph, the `Input` node has two audio outputs: `1 · Main` (the DAW's main input) and
  `2 · Sidechain` (the auxiliary input). Connect `2 · Sidechain` to the `Sidechain` input of the
  hosted plugin (for example MCCompressor's `2 · Sidechain`) to send it the sidechain.

## Graph, latency and robustness

- **VST3 compatibility**: the backend explicitly activates all audio and event buses
  (`IComponent::activateBus`) before `setActive(true)`; without this, third-party VST3 instruments
  (Kontakt 8, Surge XT, etc.) silently ignored MIDI notes and produced no sound. VST3 shell modules
  with multiple classes (Waves WaveShell) load the class matching the node's saved class id, and
  zero-channel placeholder buses are hidden from the graph while preserved in the plugin's
  `ProcessData` bus list.
- **Latency compensation**: parallel branches of the graph are aligned by preallocated delay lines
  (no allocation on the audio thread), and the graph's total latency is reported to the DAW
  (`set_latency_samples`) and permanently displayed in the footer ("Global latency: N smp. (X.XX
  ms)", converted using the DAW sample rate).
- **CPU and RAM usage**: right next to latency, the footer displays `CPU X.X % | RAM N MB` (DAW
  process, CPU accumulated across all threads, 100% = one full core; resident RAM), refreshed every
  0.5 s via Windows counters (`GetProcessTimes`, `GetProcessMemoryInfo`) or Linux `/proc/self/stat`
  and `/proc/self/statm`, with no thread or call on the audio thread. When the center column is
  narrow, labels switch to a compact form (`Lat. N smp.`, `CPU … RAM …`) and then the Audio/MIDI
  legend disappears so nothing overlaps.
- **Hosted plugin errors**: if a plugin returns an error during processing, its node is isolated as
  pass-through (audio and MIDI) and the rest of the graph keeps running; loading or configuration
  errors are reported without interrupting the active graph.
- **Hosted plugin windows**: they are normally created on the loader thread (like plugin instances).
  If the same VST3 module is already loaded by the DAW — for example a KhordMagnetik (JUCE) present
  directly in an Ableton Live project — the editor is created on the DAW's UI thread, to avoid a
  deadlock between the plugin's `MessageManager`/toolkit and the parent window (Ableton Live stops
  responding when the editor opens). This DAW-thread path is only used when the calling thread is
  the registered DAW UI thread: in the standalone app no DAW UI thread exists (its baseview message
  loop only pumps the main window), so a module that is already mapped in-process — for example a
  Waves WaveShell still mapped after a reload — keeps its editor on the loader host thread instead
  of opening a blank window that cannot be closed.
- **Plugin thumbnails**: the on-disk thumbnail cache is keyed by the plugin module path **and** the
  plugin class id, so plugins sharing one shell file (Waves WaveShell, multi-plugin CLAP libraries)
  each keep their own preview instead of showing the first plugin's image. Opening a node's editor
  captures/refreshes its own thumbnail.
