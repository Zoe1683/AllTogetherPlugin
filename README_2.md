<p align="center">
  <img src="assets/icons/AllTogetherPlugin-128.png" alt="AllTogetherPlugin logo" width="128">
</p>

# AllTogetherPlugin: simplified guide

AllTogetherPlugin is a plugin for music software (a DAW) that works as a **toolbox**: it runs other
plugins (virtual instruments and effects) inside one window, connects them, and keeps everything
saved with your project. You can also use it on its own, without a DAW, as a standalone
application.

It runs on Windows 11 (64-bit) and Linux (64-bit), in VST3 and CLAP formats.

## What is it for?

In a DAW, each instrument or effect is a separate plugin placed on a track. AllTogetherPlugin
changes that: you put **one plugin** on your track and place all the ones you want inside it, as
**boxes linked by cables**.

For example, you can:

- load an external synth, a reverb and a compressor in the same window;
- connect the synth output to the reverb input, then to the compressor, then to the output;
- also connect MIDI notes so an arpeggiator plays the synth;
- add modules included with the plugin (synths, effects, LFO, sequencer, etc.) without installing
  anything else;
- control several settings with one knob (a "macro");
- save everything with your project, or in a patch file.

## The three versions

| Version | File | Who is it for? |
|---|---|---|
| **Standard version** | `AllTogetherPlugin.vst3` or `AllTogetherPlugin.clap` | Everyday use: host instruments and effects in the graph. |
| **FX version** | `AllTogetherPluginFX.vst3` or `AllTogetherPluginFX.clap` | Same features, but shown as an "effect" in DAWs that separate instruments and effects. |
| **Standalone version** | `AllTogetherPlugin.exe` (Windows) or `AllTogetherPlugin` (Linux) | Work without a DAW, with the same interface and graph. |

VST3 and CLAP are two plugin formats. Pick the one your DAW accepts. You can install both versions
side by side. Projects are not directly interchangeable between the standard and FX versions: use a
patch or JSON export to move a sound from one format to the other.

## Installation

### Windows

1. Extract the release archive.
2. **VST3**: copy the `AllTogetherPlugin.vst3` and/or `AllTogetherPluginFX.vst3` folders into
   `C:\Program Files\Common Files\VST3`.
3. **CLAP** (optional): copy `AllTogetherPlugin.clap`, `AllTogetherPluginFX.clap` and
   `together-plugin-scan.exe` into `C:\Program Files\Common Files\CLAP`. The
   `together-plugin-scan.exe` file is a small helper that lets AllTogetherPlugin list your plugins.
   It must stay next to the `.clap` files.
4. **Standalone version** (optional): keep `AllTogetherPlugin.exe`, `together-plugin-scan.exe` and
   the `assets` folder in the same folder (for example
   `C:\Program Files\AllTogetherPlugin\`).
5. Restart your DAW and rescan plugins if it asks.

### Linux

1. Extract the release archive.
2. Copy `AllTogetherPlugin.vst3` and/or `AllTogetherPluginFX.vst3` into `~/.vst3`.
3. Copy `AllTogetherPlugin.clap`, `AllTogetherPluginFX.clap` and `together-plugin-scan` into
   `~/.clap`. The scanner must stay next to the `.clap` files.
4. For the standalone version, keep `AllTogetherPlugin` and `together-plugin-scan` in the same
   folder. The `AllTogetherPlugin` file must stay executable.

## First steps

1. **Add the plugin** on a track in your DAW, or launch the standalone version.
2. **Open the window.** On the left you see the plugin list, in the centre the graph (boxes and
   cables), and on the right the settings of the selected node. You can change the interface
   language in Settings (gear icon): pick `English` or `Français`.
3. **Add an instrument or effect**: open the folder you want in the left browser, then double-click
   the plugin or drag it into the graph. The **Modules** category at the top of the list contains
   the tools and instruments included with AllTogetherPlugin.
4. **Connect the boxes**: each box has input and output ports. Drag a cable from an output port to
   an input port. Audio cables are blue, MIDI cables are orange. For a simple setup: `Input` (DAW
   input) to the instrument, then the instrument to `Output` (to the DAW).
5. **Play**: click the plugin node, then use its mini keyboard in its window, or play your MIDI
   keyboard. Without a MIDI cable, built-in modules that need notes receive the DAW notes
   automatically.
6. **Open a hosted plugin interface**: double-click its node. This window stays above other
   windows, including the DAW's.
7. **Save**: your DAW project saves the whole graph and the plugin settings. The standalone version
   saves the session on exit and restores it at the next launch.

### No sound?

Check in this order: the `Input` cable to the instrument, the instrument cable to `Output`, the node
and DAW volume, and the MIDI port chosen in the standalone version. If a note stays stuck, click the
red `Panic MIDI` button: it sends note-off for all held notes.

## Interface at a glance

- **Top bar**: macro buttons, `Matrix` (assignment table), `Learn` (learning by click), `Learn MIDI
  CC`, `Add a macro`, `Panic MIDI` and `Capture Thumbnail` (captures the plugin thumbnail shown on
  its node).
- **Left browser**: installed plugins (searchable and grouped by manufacturer) and the `Modules`
  category. You can shrink it with the `«` button and resize it as you like.
- **Centre graph**: boxes (nodes) and their cables. Click a node to select it, drag it to move it.
  Nodes never overlap: they slide automatically to the nearest free spot.
- **Right panel**: list of editable parameters for the selected node, with search, a filter (all,
  assigned, unassigned) and the `Recent Touched` list of the last settings you touched.
- **Footer**: overall graph latency, CPU and RAM usage, last MIDI CC or aftertouch received, and
  the `Parameters` button.
- **Gear tab**: language, wavetable folders, plugin sorting and grouping, VST3/CLAP duplicates, and
  the audio and MIDI settings for the standalone version.

## Cables and ports

Each box has **ports**:

- **audio** ports carry sound (blue);
- **MIDI** ports carry notes and commands (orange).

An audio input can receive several cables: the sounds add together. A MIDI input can also receive
several: events are merged in time order. The graph refuses any connection that creates a loop, to
avoid runaway feedback.

**Modulation** cables (linking a macro or LFO to a parameter) are purple, green (for MIDI CC) or
orange (for aftertouch).

Right-clicking an audio or MIDI cable opens a menu: you can set its **volume** (-60 dB to +12 dB),
filter one **MIDI channel** (1 to 16) or delete the cable. These settings apply live and are saved.

Right-clicking the `Output` node lets you add up to 32 stereo outputs to the DAW. Each extra output
matches an extra pair of channels that you route in the DAW (for example with REAPER's pin
connector).

## Everyday controls

- **Adjust a value**: click and drag a knob or slider.
- **Fine adjustment**: hold `Shift` while dragging, in 1% steps.
- **Type a number**: click the value, type the number, confirm with `Enter`. Units are accepted
  (`%`, `Hz`, `ms`, `dB`, or a note such as `C4`).
- **Back to default**: double-click the knob or value.
- **Duplicate a node**: `Ctrl+D`, or right-click then `Duplicate Node`. The copy keeps all the
  settings of the original node.
- **Undo / redo**: `Ctrl+Z` and `Ctrl+Y`.
- **Collapse a module card**: click the small arrow `▾`/`▸` in its header. This hides its controls
  and saves screen space, without cutting the sound.
- **Shrink a side panel**: `«` and `»` buttons. The chosen width is kept.

## Macros and modulation

A **macro** is a knob you create and can link to any setting (volume, filter, synth cutoff, etc.).
Turning the macro is the same as turning all the settings linked to it. A patch starts with 8
macros; the `Add a macro` button adds as many as you need. Right-click a macro to rename, delete,
change its colour or reorder it.

A **modulation source** is a signal that moves a setting by itself: a macro, LFO, envelope,
sequencer, audio level follower (Audio Sidechain), MIDI controller (CC) or aftertouch. Each source
can drive up to 16 parameters.

### How do I create an assignment?

There are three methods:

1. In the **matrix** (`Matrix`), click `Add Row`: choose the source, node, parameter, minimum,
   maximum and curve type. A row with no chosen parameter stays inactive until you select a target.
2. With **Learn**: click the `Learn` button and a macro (or modulator), then touch the setting to
   control. Learning stops by itself after the first success.
3. **Directly in the graph**: drag a cable from the small purple connector of a macro or module to
   the target connector on the node.

For a MIDI controller, use the green `Learn MIDI CC` button: touch the controller (the mod wheel by
default), then the parameter to control. For aftertouch, use the orange `Learn Aftertouch` button
in the matrix. The last received value appears in the footer.

When several assignments target the same parameter, their contributions add together. A row whose
target has disappeared stays visible with "missing target".

**DAW-side limit**: the first 16 macros of the patch can be automated from your DAW. Later macros
work in the interface and for the sound, but are not exposed to DAW automation. In the same way, the
first 32 parameter slots exposed in the graph correspond to the DAW generic parameters `P1..P32`.

## Built-in modules

The **Modules** category in the left browser contains ready-to-use tools that work without
installing an external plugin. You add and connect them like other nodes: a module with an audio
input and output connects with blue cables, a MIDI module with orange cables. You can reach all
their settings from macros, the matrix and modulators.

### Modulation sources

- **LFO**: produces a wave that goes up and down in a loop (sine, triangle, saw, square, sample and
  hold, smoothed random noise) to vary a setting. It can follow the DAW tempo (with dotted and
  triplet variants). The wave displays live with its playhead.
- **ADSR Envelope**: shapes a setting in four stages (attack, decay, sustain, release), triggered by
  incoming MIDI notes. Useful to open a filter or volume on each note.
- **Step Sequencer**: plays a series of values (up to 64 steps) over time. You draw the bars with
  the mouse. It can follow tempo and offers several directions (forward, reverse, ping-pong,
  random), smoothing and pages.
- **Audio Sidechain**: follows the level of a sound (DAW external input or another module output)
  and turns it into a modulation value. Handy to make an effect "pump" with another sound. Settings:
  attack, release, input gain and detection (peak or RMS).

### Audio effects and processing

- **Filter**: a very complete filter with a live response curve display. It offers classic filters
  (low-pass, high-pass, band-pass, notch, 12 or 24 dB), analogue and saturated models (Analog,
  Dirty, Ladder, Digital), morphing filters (Notch Blend, BPN), special characters (TB-303 style
  Diode, Formant with an XY pad for vowels, Comb, Phaser, Spectral) and controls for cutoff,
  resonance, drive, mix, transpose, etc.
- **Utility**: a simple but complete correction tool. Input side: left and right phase flip, channel
  choice (stereo, left, right, swap), stereo width (0 to 200%), `Mono` button, `Bass Mono` (brings
  low frequencies to the centre, frequency adjustable from 50 to 500 Hz) and `Audition` button
  (listen only to the low band). Output side: gain, balance, mute and `DC` filter that removes
  continuous offsets.

### MIDI tools

- **MIDI Channel Selector**: shows the last MIDI channel received. Two mode buttons switch between
  Filter (pick the allowed channels in a grid, with All / None shortcuts) and Remap (choose a
  "From" channel and a "To" channel in two dropdowns).
- **MIDI Splitter**: splits MIDI notes between up to 4 outputs. A colored bar shows each output's
  note range, and the header shows the last input note and its velocity. Each output has a
  renameable label (default "Output"), a note range, a velocity range, toggles for Notes / CC / PB
  messages and a channel selector, plus a × button to remove it (the last output stays). "+ Add an
  output" shows the next output. The "Unrouted notes" menu chooses whether unmatched notes are
  ignored or sent to a 5th "rest" output. A Note Off always follows the route of its Note On, even
  if the rules change while the note is held.
- **Transpose / velocity**: transposes notes in semitones and octaves, limits their range and applies
  a velocity curve.
- **Arpeggiator**: turns a held chord into an arpeggio. It offers many note and octave orders,
  tempo sync, velocity, `Gate` (note length), swing, note probability, random options and a `Latch`
  mode that holds the played chord after you release the keys.

### Generators (instruments)

- **Wavetable**: polyphonic wavetable synth. It reads `.wt` and `.wav` files, shows a 3D view of the
  table and lets you move between waveforms with the `WT Pos` slider. It includes pitch, octave,
  level, pan, unison (up to 16 detuned voices), phase, phase spread and an amplitude envelope
  (attack, decay, sustain, release) in Digital or Analog mode. An `assets/wavetables` folder is
  included, and you can add your own folders in Settings.
- **Oscillator**: a simple monophonic oscillator (sine, triangle, saw, square) with glide, pitch
  bend, an anti-click envelope and two modulation modes from an external audio signal: `Phase (PM)`
  or `Frequency (FM)`. You can chain it to build your own FM sounds.
- **FM Synth**: polyphonic 4-operator FM synth with 16 voices. Each operator uses either one of 32
  analogue waveforms (`A`) or a full wavetable (`W`, with its own `WT Pos`). Pick one of 8 preset
  algorithms or draw your own routing matrix (`Custom`), with feedback on operator 4, per-operator
  envelopes and a global amplitude envelope. Changing an operator wavetable keeps the sound going
  and does not rebuild the graph.
- **Sampler**: plays audio samples. It offers 8 slots, loading of WAV, MP3, FLAC, Ogg Vorbis and
  AIFF files, and direct recording from the audio input (up to 12 s). You can play one-shot, loop or
  with an ADSR envelope, forward, reverse or ping-pong, polyphonic or monophonic, with a root note
  (`Root`), a playback range and a loop zone.
- **Granular**: a MIDI-driven granular synth. It cuts a sample into small grains and plays them
  around a moving position. Each held note spawns its own grain cloud, with settings for size,
  density, pitch, randomisation, amplitude envelope and rhythmic sync. Without a held note it stays
  silent.

## Using Sidechain with the DAW

AllTogetherPlugin exposes an extra stereo audio input called `Sidechain` (channels 3/4 on the DAW
side, set in the plugin's inputs/outputs button). In the graph, the `Input` node has two audio
outputs: `1 · Main` (the DAW main input) and `2 · Sidechain` (the auxiliary input). Connect
`2 · Sidechain` to the hosted plugin's `Sidechain` input (for example a compressor) so it receives
this control signal.

## Standalone version: audio, MIDI and saving

In the browser's gear tab, the **Audio & MIDI (standalone)** section sets:

- the **output engine**: `WASAPI` or `ASIO` on Windows, `ALSA` on Linux;
- the **output device** (default device or a specific driver such as ASIO4ALL or your sound card
  driver);
- the **sample rate** (44100 to 192000 Hz), **bit depth** (16-bit, 24-bit or 32-bit float) and
  **buffer size** (64 to 2048 samples, with latency shown in ms);
- the **tempo (BPM)** from 20 to 300, applied live to synced LFOs, sequencers, arpeggiators and
  hosted plugins;
- the **MIDI inputs and outputs**: several devices can be enabled at once in the checkbox lists.
  All active inputs are merged, and outgoing MIDI is sent to every active output.

Changes apply with `Apply` without restarting the application. `Refresh devices` re-reads the device
list and `Defaults` restores the default settings. If a problem occurs (unsupported sample rate,
busy driver), a red message appears and the configuration that worked is restored. MIDI problems
appear in orange.

The complete session (graph, modules, macros, hosted plugin states) is saved automatically on exit
to `%APPDATA%\AllTogetherPlugin\standalone-autosave.json` on Windows, or to
`$XDG_CONFIG_HOME/AllTogetherPlugin/` (default `~/.config/AllTogetherPlugin/`) on Linux, then
restored at the next launch. Audio settings and the scanned plugin list are shared with the plugin
version.

**Standalone limitations**: hardware audio inputs are not connected (only the graph output is
played), so there is no hardware Sidechain. The `--help` command lists the launch options
(`--backend`, `--output-device`, `--midi-input`, `--midi-output`, `--sample-rate`, `--period-size`,
`--tempo`, etc.).

## Formats, folders and plugin scanning

- AllTogetherPlugin is **64-bit only**; 32-bit plugins are not accepted.
- Standard plugin folders are:
  - Windows: `C:\Program Files\Common Files\VST3` and `C:\Program Files\Common Files\CLAP`;
  - Linux: `~/.vst3`, `~/.clap`, `~/.local/share/vst3`, `~/.local/share/clap`,
    `/usr/local/lib/vst3`, `/usr/local/lib/clap`, `/usr/lib/vst3`, `/usr/lib/clap` and
    `/usr/lib/x86_64-linux-gnu/vst3`.
  - You can add more folders in the scan tab.
- Scanning runs in a separate process, one plugin at a time, and keeps a list in a cache. Each
  plugin gets 60 seconds to answer, then a second chance of 120 seconds if it is slow. Shell
  binaries that group several plugins (WaveShell, multi-plugin CLAP libraries) are recognised: the
  exact plugin chosen in the browser is found again when the project is reopened.
- A plugin can have up to 64 input and output buses, with up to 16 channels per bus. Multi-output
  instruments such as Kontakt or HALion Sonic show each port in a readable grid; an `Outputs N`
  button collapses this grid to keep the node compact.
- **On Linux**: the AllTogetherPlugin interface, VST3/CLAP hosting, audio and MIDI routing,
  parameters, automation and the standalone version work. **Hosted plugin native windows** and
  thumbnail capture are currently Windows-only: on Linux a hosted plugin loads and processes sound
  normally, but its interface does not open. The special keyboard shortcut workaround for
  REAPER/Ableton on Windows is not active on Linux; normal interface keyboard input works.

## Settings and saving

- **Settings** (gear icon): standalone Audio & MIDI, extra wavetable folders, language (`English`
  by default or `Français`, applied immediately to the whole interface), VST3/CLAP duplicates,
  classification folders and list sorting.
- **Patch presets**: you can mark a preset as a favourite with a star and filter with `Favorites
  only`. Favourites are saved in `browser-settings.json`.
- **Saving**: the current patch format is version 12 (module nodes, parameters, channels, splitter
  rules, macro/modulator/MIDI CC/aftertouch assignments, sequencer and arpeggiator steps, number
  of stereo outputs). Projects from versions 6 to 11 stay compatible and their old settings are
  converted automatically.
- **Tempo and transport**: the DAW's tempo, time signature, position and play/stop state are passed
  to modules and hosted plugins.

## Performance and display

- The interface is drawn by the graphics card (wgpu: Direct3D 12 or Vulkan on Windows, Vulkan on
  Linux), whatever the card maker (AMD, Intel, NVIDIA). If you hit a problem, the `WGPU_BACKEND`
  environment variable (`dx12`, `vulkan`, `gl`) forces a mode.
- The interface runs at 60 frames per second when something moves (animated modulator, meter,
  dragging, loading), and switches to a very low-power mode when idle: it only redraws when you
  touch something, with a slow CPU/RAM counter refresh. Collapsing animated module cards saves more
  graphics card work, without touching the sound.
- **Latency** of parallel graph branches is compensated automatically, and the total latency is
  shown in the footer and reported to the DAW.
- The footer also shows the DAW process **CPU** and **RAM** usage, updated every 0.5 seconds.

## Troubleshooting

- **Stuck note**: click `Panic MIDI` (red button). It sends note-off for all notes held by hosted
  plugins.
- **A plugin does not appear in the list**: check the folder in the scan tab, then run the scan
  again. A slow plugin can take up to 60 seconds, with a second attempt of 120 seconds.
- **A hosted plugin window does not open on Linux**: this is a known Linux limitation; the plugin
  still works for sound.
- **The keyboard does not respond in REAPER or Ableton on Windows**: an internal fix is already
  active for both DAWs, nothing to set.
- **The sound cuts out or sounds odd after a change**: check the cables and remove any modulation
  cables driving a volume or filter to an extreme value.
- **Audio configuration fails in the standalone version**: read the red message and use `Refresh
  devices` or `Defaults`. The last valid configuration is restored.

## Building from source (optional, for developers)

Requirements: stable Rust and a C toolchain with the system audio and graphics libraries. On
Windows (`x86_64-pc-windows-msvc`), install Visual Studio Build Tools. On Linux (Ubuntu 24.04),
install the development packages listed in the main README (`build-essential`, `pkg-config`, ALSA,
X11, Wayland, OpenGL/EGL libraries, etc.).

```powershell
cargo build --workspace
cargo test --workspace
cargo xtask bundle together-plugin --release
```

The last command produces in `target/bundled/` the standard and FX VST3 and CLAP versions, the
standalone version, the `together-plugin-scan` scanner, the bundled wavetables and the icons.

Optional validation with `pluginval` (VST3) and the scanner (CLAP):

```powershell
pluginval.exe --strictness-level 5 --validate "target\bundled\AllTogetherPlugin.vst3"
pluginval.exe --strictness-level 5 --validate "target\bundled\AllTogetherPluginFX.vst3"
together-plugin-scan.exe --plugin "target\bundled\AllTogetherPlugin.clap"
together-plugin-scan.exe --plugin "target\bundled\AllTogetherPluginFX.clap"
```

## Quick glossary

- **DAW**: music software (REAPER, Ableton Live, FL Studio, Bitwig, Cubase...).
- **Plugin**: a small program added to a DAW, such as a virtual instrument or an effect.
- **Plugin host**: a program that runs other plugins inside itself. AllTogetherPlugin plays that
  role.
- **VST3 / CLAP**: standard plugin formats. A plugin can exist in one, the other or both.
- **MIDI**: the language of notes and commands (key presses, wheel, pedal). MIDI contains no sound:
  it describes what to play.
- **Audio**: the sound itself, as a digital signal.
- **Bus / port**: an input or output path of a box. A bus can carry several channels (for example
  stereo = 2 channels).
- **Cable**: a link between an output port and an input port.
- **Sidechain**: an audio signal used to control another treatment (for example a compressor that
  reacts to the kick drum).
- **Macro**: a knob you create to control one or more settings.
- **Modulation**: varying a setting automatically with a macro, LFO, envelope, etc.
- **LFO**: "low-frequency oscillator", produces a slow wave to animate a setting.
- **ADSR**: the four stages of an envelope: Attack, Decay, Sustain, Release.
- **Wavetable**: a table of waveforms you move through to change the timbre of a sound.
- **FM**: frequency modulation, a technique where one operator modulates another to create rich
  timbres.
- **Patch / preset**: a saved set of settings you can reuse.
- **Latency**: the short delay between sending a sound and hearing it, in milliseconds.
- **Buffer**: the size of sound packets processed at once. A smaller buffer gives lower latency, but
  needs a faster computer.
- **Sample rate**: the number of sound measurements per second (44100, 48000 Hz...).