//! Built-in graph modules: modulators (LFO, ADSR envelope), audio modules (filter, utility) and
//! MIDI modules (channel selector, splitter, transpose/velocity).
//!
//! Every module exposes normalized parameters stored in a lock-free [`ModuleControl`] shared
//! between the UI/loader thread and the audio thread. The audio-thread `BuiltinModule::process`
//! methods never allocate, lock, log or panic: all scratch state is fixed-size and preallocated,
//! and MIDI events are only written into preallocated output buffers (capacity guarded).

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::error::{HostError, Result};
use crate::graph::NodeId;
use crate::i18n::{language, tr, Language};
use crate::instance::{AudioInputBus, AudioOutputBus, ParamId};
use crate::midi::MidiEvent;
use crate::sample::{self, RecorderBuffer, SampleBuffer};
use crate::wavetable::{self, Wavetable};
use signalsmith_stretch::Stretch;

/// Number of rule outputs of the MIDI splitter (plus the optional "reste" output).
pub const MODULE_SPLITTER_RULE_COUNT: usize = 4;
/// Total MIDI output ports of the splitter: 4 rule outputs + 1 "reste" output.
pub const MODULE_SPLITTER_OUTPUT_COUNT: usize = MODULE_SPLITTER_RULE_COUNT + 1;
/// Maximum number of parameters on a built-in module (fixed on the stack in the audio path).
pub const MODULE_MAX_PARAMETERS: usize = 67;
/// Maximum number of programmable steps of the step-sequencer modulator.
pub const MODULE_SEQUENCER_MAX_STEPS: usize = 64;
/// Number of sample slots of the Sampler module (Round robin / Random).
pub const SAMPLER_SAMPLE_SLOTS: usize = 8;
/// Number of MIDI controllers addressable as modulation sources in the matrix.
pub const MIDI_CC_COUNT: usize = 128;
/// Direct note-off routing table of the MIDI splitter: one byte per (channel, key), high bit =
/// active, low bits = output mask.
const SPLITTER_NOTE_SLOTS: usize = 16 * 128;
const SPLITTER_ROUTE_ACTIVE: u8 = 0x80;
/// Capacity of the preallocated MIDI event buffers (matches the graph capacity).
const MODULE_MIDI_CAPACITY: usize = 512;

/// Source tag stored in `MacroAssignment::macro_id` when the source of a modulation assignment is
/// a modulator module node instead of a macro. The lower 63 bits hold the [`NodeId`].
pub const MODULATOR_SOURCE_TAG: u64 = 1u64 << 63;
/// Source tag stored in `MacroAssignment::macro_id` when the source is an incoming MIDI control
/// change. The controller number (`0..=127`) is stored in the low seven bits.
pub const MIDI_CC_SOURCE_TAG: u64 = 1u64 << 62;
/// Source tag stored in `MacroAssignment::macro_id` when the source is incoming MIDI aftertouch.
/// The low bit selects polyphonic key pressure (`1`) instead of channel pressure (`0`).
pub const AFTERTOUCH_SOURCE_TAG: u64 = 1u64 << 61;
/// Bits reserved by every non-macro modulation source tag.
const SOURCE_KIND_TAGS: u64 = MODULATOR_SOURCE_TAG | MIDI_CC_SOURCE_TAG | AFTERTOUCH_SOURCE_TAG;

/// Builds a modulation source identifier referencing modulator module `node`.
pub const fn modulator_source_id(node: NodeId) -> u64 {
    MODULATOR_SOURCE_TAG | node as u64
}

/// Whether `source_id` references a modulator module node.
pub const fn is_modulator_source_id(source_id: u64) -> bool {
    source_id & MODULATOR_SOURCE_TAG != 0
}

/// Node identifier encoded in a modulator source identifier (`None` for macro sources).
pub const fn modulator_source_node(source_id: u64) -> Option<NodeId> {
    if is_modulator_source_id(source_id) {
        Some((source_id & !MODULATOR_SOURCE_TAG) as NodeId)
    } else {
        None
    }
}

/// Builds the modulation source identifier of MIDI controller `controller` (`0..=127`).
pub const fn midi_cc_source_id(controller: u8) -> u64 {
    MIDI_CC_SOURCE_TAG | (controller as u64 & 0x7F)
}

/// Whether `source_id` references an incoming MIDI control-change source.
pub const fn is_midi_cc_source_id(source_id: u64) -> bool {
    source_id & (MODULATOR_SOURCE_TAG | MIDI_CC_SOURCE_TAG) == MIDI_CC_SOURCE_TAG
        && source_id & !(MIDI_CC_SOURCE_TAG | 0x7F) == 0
}

/// MIDI controller number encoded in a MIDI-CC source identifier.
pub const fn midi_cc_source_controller(source_id: u64) -> Option<u8> {
    if is_midi_cc_source_id(source_id) {
        Some((source_id & 0x7F) as u8)
    } else {
        None
    }
}

/// Builds the modulation source identifier of aftertouch: channel pressure when `poly` is false,
/// polyphonic key pressure when `poly` is true.
pub const fn aftertouch_source_id(poly: bool) -> u64 {
    AFTERTOUCH_SOURCE_TAG | if poly { 1 } else { 0 }
}

/// Whether `source_id` references an incoming aftertouch source (channel or polyphonic).
pub const fn is_aftertouch_source_id(source_id: u64) -> bool {
    source_id & SOURCE_KIND_TAGS == AFTERTOUCH_SOURCE_TAG
        && source_id & !(AFTERTOUCH_SOURCE_TAG | 1) == 0
}

/// Whether an aftertouch source identifier selects polyphonic key pressure (`true`) rather than
/// channel pressure (`false`).
pub const fn aftertouch_source_is_poly(source_id: u64) -> bool {
    is_aftertouch_source_id(source_id) && source_id & 1 == 1
}

/// Kind of a built-in module node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModuleKind {
    Lfo,
    Envelope,
    StepSequencer,
    AudioSidechain,
    Filter,
    Utility,
    MidSideSplitter,
    MidiChannelSelector,
    MidiSplitter,
    MidiTransposeVelocity,
    Arp,
    Wavetable,
    Oscillator,
    FmSynth,
    Sampler,
    Granular,
}

impl ModuleKind {
    /// All built-in modules in browser display order.
    pub const ALL: [ModuleKind; 16] = [
        ModuleKind::Lfo,
        ModuleKind::Envelope,
        ModuleKind::StepSequencer,
        ModuleKind::AudioSidechain,
        ModuleKind::Filter,
        ModuleKind::Utility,
        ModuleKind::MidSideSplitter,
        ModuleKind::MidiChannelSelector,
        ModuleKind::MidiSplitter,
        ModuleKind::MidiTransposeVelocity,
        ModuleKind::Arp,
        ModuleKind::Wavetable,
        ModuleKind::Oscillator,
        ModuleKind::FmSynth,
        ModuleKind::Sampler,
        ModuleKind::Granular,
    ];

    /// Stable identifier used in saved patches and browser entries.
    pub const fn id(self) -> &'static str {
        match self {
            ModuleKind::Lfo => "lfo",
            ModuleKind::Envelope => "envelope",
            ModuleKind::StepSequencer => "step_sequencer",
            ModuleKind::AudioSidechain => "audio_sidechain",
            ModuleKind::Filter => "filter",
            ModuleKind::Utility => "utility",
            ModuleKind::MidSideSplitter => "mid_side_splitter",
            ModuleKind::MidiChannelSelector => "midi_channel_selector",
            ModuleKind::MidiSplitter => "midi_splitter",
            ModuleKind::MidiTransposeVelocity => "midi_transpose_velocity",
            ModuleKind::Arp => "arp",
            ModuleKind::Wavetable => "wavetable",
            ModuleKind::Oscillator => "oscillator",
            ModuleKind::FmSynth => "fm_synth",
            ModuleKind::Sampler => "sampler",
            ModuleKind::Granular => "granular",
        }
    }

    /// Parses a stable module identifier.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.id().eq_ignore_ascii_case(id))
    }

    /// Canonical (English) name used for stored node names and duplicate detection.
    pub const fn canonical_label(self) -> &'static str {
        match self {
            ModuleKind::Lfo => "LFO",
            ModuleKind::Envelope => "ADSR Envelope",
            ModuleKind::StepSequencer => "Step Sequencer",
            ModuleKind::AudioSidechain => "Audio Sidechain",
            ModuleKind::Filter => "Filter",
            ModuleKind::Utility => "Utility",
            ModuleKind::MidSideSplitter => "Mid/Side Splitter",
            ModuleKind::MidiChannelSelector => "MIDI Channel Selector",
            ModuleKind::MidiSplitter => "MIDI Splitter",
            ModuleKind::MidiTransposeVelocity => "Transpose / Velocity",
            ModuleKind::Arp => "Arpeggiator",
            ModuleKind::Wavetable => "Wavetable",
            ModuleKind::Oscillator => "Oscillator",
            ModuleKind::FmSynth => "FM Synth",
            ModuleKind::Sampler => "Sampler",
            ModuleKind::Granular => "Granular",
        }
    }

    /// Localized name for a specific language.
    pub const fn label_for(self, language: Language) -> &'static str {
        match (self, language) {
            (ModuleKind::Lfo, _) => "LFO",
            (ModuleKind::Envelope, Language::En) => "ADSR Envelope",
            (ModuleKind::Envelope, Language::Fr) => "Enveloppe ADSR",
            (ModuleKind::StepSequencer, Language::En) => "Step Sequencer",
            (ModuleKind::StepSequencer, Language::Fr) => "Séquenceur pas-à-pas",
            (ModuleKind::AudioSidechain, _) => "Audio Sidechain",
            (ModuleKind::Filter, Language::En) => "Filter",
            (ModuleKind::Filter, Language::Fr) => "Filtre",
            (ModuleKind::Utility, Language::En) => "Utility",
            (ModuleKind::Utility, Language::Fr) => "Utilitaire",
            (ModuleKind::MidSideSplitter, Language::En) => "Mid/Side Splitter",
            (ModuleKind::MidSideSplitter, Language::Fr) => "Séparateur Mid/Side",
            (ModuleKind::MidiChannelSelector, Language::En) => "MIDI Channel Selector",
            (ModuleKind::MidiChannelSelector, Language::Fr) => "Sélecteur de canal MIDI",
            (ModuleKind::MidiSplitter, Language::En) => "MIDI Splitter",
            (ModuleKind::MidiSplitter, Language::Fr) => "Séparateur MIDI",
            (ModuleKind::MidiTransposeVelocity, Language::En) => "Transpose / Velocity",
            (ModuleKind::MidiTransposeVelocity, Language::Fr) => "Transposeur / vélocité",
            (ModuleKind::Arp, Language::En) => "Arpeggiator",
            (ModuleKind::Arp, Language::Fr) => "Arpégiateur",
            (ModuleKind::Wavetable, _) => "Wavetable",
            (ModuleKind::Oscillator, Language::En) => "Oscillator",
            (ModuleKind::Oscillator, Language::Fr) => "Oscillateur",
            (ModuleKind::FmSynth, _) => "FM Synth",
            (ModuleKind::Sampler, _) => "Sampler",
            (ModuleKind::Granular, _) => "Granular",
        }
    }

    /// Human-readable name shown on nodes and in the browser in the active language.
    pub fn label(self) -> &'static str {
        self.label_for(language())
    }

    /// Short description shown in the browser details strip.
    pub fn description(self) -> &'static str {
        match self {
            ModuleKind::Lfo => tr(
                "Free or tempo-synced LFO modulator, retriggerable per note",
                "Modulateur LFO libre ou synchronisé au tempo, redéclenchable par note",
            ),
            ModuleKind::Envelope => tr(
                "ADSR envelope triggered by MIDI notes",
                "Enveloppe ADSR déclenchée par les notes MIDI",
            ),
            ModuleKind::StepSequencer => tr(
                "Tempo-synced step modulator (up to 64 steps) with direction and smoothing",
                "Modulateur pas-à-pas synchronisé au tempo (jusqu'à 64 pas) avec direction et lissage",
            ),
            ModuleKind::AudioSidechain => tr(
                "Tracks the level of an external or internal audio input and generates modulation",
                "Suit le niveau d'une entrée audio externe ou interne et génère une modulation",
            ),
            ModuleKind::Filter => tr(
                "Stereo low-pass, high-pass, band-pass or notch filter",
                "Filtre stéréo passe-bas, passe-haut, passe-bande ou coupe-bande",
            ),
            ModuleKind::Utility => tr(
                "Gain, balance, stereo width, channel mode, phase, mono bass, mute and DC filter",
                "Gain, balance, largeur stéréo, mode de canal, phase, basses mono, mute et filtre DC",
            ),
            ModuleKind::MidSideSplitter => tr(
                "Splits a stereo input into Mid (L + R) and Side (L - R) stereo outputs",
                "Sépare une entrée stéréo en sorties stéréo Mid (L + R) et Side (L - R)",
            ),
            ModuleKind::MidiChannelSelector => tr(
                "Filters MIDI channels or remaps one channel",
                "Filtre les canaux MIDI ou remappe un canal",
            ),
            ModuleKind::MidiSplitter => tr(
                "Routes MIDI to 4 outputs by notes, velocity, channels and types",
                "Répartit le MIDI vers 4 sorties selon touches, vélocité, canaux et types",
            ),
            ModuleKind::MidiTransposeVelocity => tr(
                "Semitone/octave transposition, note range and velocity curve",
                "Transposition demi-tons/octaves, plage de touches et courbe de vélocité",
            ),
            ModuleKind::Arp => tr(
                "Tempo-synced MIDI arpeggiator with note/octave orders, gating and randomization",
                "Arpégiateur MIDI synchronisé au tempo, ordres de notes/octaves, gate et randomisation",
            ),
            ModuleKind::Wavetable => tr(
                "Polyphonic wavetable sound generator (MIDI in, stereo audio out) with 3D wavetable view and amplitude VCA envelope",
                "Générateur de son wavetable polyphonique (MIDI en entrée, audio stéréo en sortie) avec vue 3D de la wavetable et enveloppe d'amplitude VCA",
            ),
            ModuleKind::Oscillator => tr(
                "Monophonic wavetable-based oscillator (sine, triangle, saw, square) with glide, pitch bend and audio-rate FM/PM input",
                "Oscillateur monophonique à table d'ondes (sinus, triangle, dent de scie, carré) avec glide, pitch bend et entrée FM/PM à taux audio",
            ),
            ModuleKind::FmSynth => tr(
                "Polyphonic 4-operator FM synthesizer (8 algorithms, feedback, per-operator ratio/fine/level and ADSR envelopes)",
                "Synthétiseur FM polyphonique à 4 opérateurs (8 algorithmes, rétroaction, ratio/fine/niveau et enveloppes ADSR par opérateur)",
            ),
            ModuleKind::Sampler => tr(
                "Stereo sampler: up to 8 samples (single, round robin, random), play/loop zones, mono glide, one-shot or loop (forward, reverse, ping-pong), pitch, finetune, varispeed and Signalsmith Stretch timestretch",
                "Sampler stéréo : jusqu'à 8 échantillons (unique, round robin, aléatoire), zones de lecture/boucle, glide mono, one-shot ou boucle (avant, inversé, ping-pong), pitch, finetune, varispeed et timestretch Signalsmith Stretch",
            ),
            ModuleKind::Granular => tr(
                "Real-time granular synth: position, scan speed, grain size/rate, random group, velocity, stereo width, amplitude envelope, pitch, pan, root note, loop region, phase align, warm start and grain sync",
                "Synthèse granulaire en temps réel : position, vitesse de balayage, taille/fréquence des grains, groupe aléatoire, vélocité, largeur stéréo, enveloppe d'amplitude, hauteur, pan, note racine, boucle, alignement de phase, warm start et synchronisation des grains",
            ),
        }
    }

    /// Browser category label ("Modulator", "Audio", "MIDI", "Generator").
    pub fn category_label(self) -> &'static str {
        match self {
            ModuleKind::Lfo | ModuleKind::Envelope | ModuleKind::StepSequencer => {
                tr("Modulator", "Modulateur")
            }
            ModuleKind::AudioSidechain
            | ModuleKind::Filter
            | ModuleKind::Utility
            | ModuleKind::MidSideSplitter => "Audio",
            ModuleKind::MidiChannelSelector
            | ModuleKind::MidiSplitter
            | ModuleKind::MidiTransposeVelocity
            | ModuleKind::Arp => "MIDI",
            ModuleKind::Wavetable
            | ModuleKind::Oscillator
            | ModuleKind::FmSynth
            | ModuleKind::Sampler
            | ModuleKind::Granular => tr("Generator", "Générateur"),
        }
    }

    /// Whether this module produces a modulation source usable in the matrix.
    pub const fn is_modulator(self) -> bool {
        matches!(
            self,
            ModuleKind::Lfo
                | ModuleKind::Envelope
                | ModuleKind::StepSequencer
                | ModuleKind::AudioSidechain
        )
    }

    /// Static port layout of this module kind.
    pub const fn ports(self) -> ModulePorts {
        const NONE: &[usize] = &[];
        const STEREO: &[usize] = &[2];
        const TWO_STEREO: &[usize] = &[2, 2];
        match self {
            ModuleKind::Lfo | ModuleKind::Envelope => ModulePorts {
                audio_inputs: NONE,
                audio_outputs: NONE,
                midi_inputs: 1,
                midi_outputs: 0,
            },
            ModuleKind::StepSequencer => ModulePorts {
                audio_inputs: NONE,
                audio_outputs: NONE,
                midi_inputs: 0,
                midi_outputs: 0,
            },
            ModuleKind::AudioSidechain => ModulePorts {
                audio_inputs: STEREO,
                audio_outputs: NONE,
                midi_inputs: 0,
                midi_outputs: 0,
            },
            ModuleKind::Filter | ModuleKind::Utility => ModulePorts {
                audio_inputs: STEREO,
                audio_outputs: STEREO,
                midi_inputs: 0,
                midi_outputs: 0,
            },
            ModuleKind::MidSideSplitter => ModulePorts {
                audio_inputs: STEREO,
                audio_outputs: TWO_STEREO,
                midi_inputs: 0,
                midi_outputs: 0,
            },
            ModuleKind::MidiChannelSelector
            | ModuleKind::MidiTransposeVelocity
            | ModuleKind::Arp => ModulePorts {
                audio_inputs: NONE,
                audio_outputs: NONE,
                midi_inputs: 1,
                midi_outputs: 1,
            },
            ModuleKind::MidiSplitter => ModulePorts {
                audio_inputs: NONE,
                audio_outputs: NONE,
                midi_inputs: 1,
                midi_outputs: MODULE_SPLITTER_OUTPUT_COUNT,
            },
            ModuleKind::Wavetable => ModulePorts {
                audio_inputs: NONE,
                audio_outputs: STEREO,
                midi_inputs: 1,
                midi_outputs: 0,
            },
            ModuleKind::Oscillator => ModulePorts {
                audio_inputs: STEREO,
                audio_outputs: STEREO,
                midi_inputs: 1,
                midi_outputs: 0,
            },
            ModuleKind::FmSynth => ModulePorts {
                audio_inputs: NONE,
                audio_outputs: STEREO,
                midi_inputs: 1,
                midi_outputs: 0,
            },
            ModuleKind::Sampler => ModulePorts {
                audio_inputs: STEREO,
                audio_outputs: STEREO,
                midi_inputs: 1,
                midi_outputs: 0,
            },
            ModuleKind::Granular => ModulePorts {
                audio_inputs: STEREO,
                audio_outputs: STEREO,
                midi_inputs: 1,
                midi_outputs: 0,
            },
        }
    }

    /// Descriptors of this module's real parameters (normalized `0..=1`, stable ids `1..=n`).
    pub const fn parameters(self) -> &'static [ModuleParamDescriptor] {
        match self {
            ModuleKind::Lfo => &LFO_PARAMS,
            ModuleKind::Envelope => &ENVELOPE_PARAMS,
            ModuleKind::StepSequencer => &STEP_SEQUENCER_PARAMS,
            ModuleKind::AudioSidechain => &AUDIO_SIDECHAIN_PARAMS,
            ModuleKind::Filter => &FILTER_PARAMS,
            ModuleKind::Utility => &UTILITY_PARAMS,
            ModuleKind::MidSideSplitter => &[],
            ModuleKind::MidiChannelSelector => &MIDI_CHANNEL_SELECTOR_PARAMS,
            ModuleKind::MidiSplitter => &MIDI_SPLITTER_PARAMS,
            ModuleKind::MidiTransposeVelocity => &MIDI_TRANSPOSE_VELOCITY_PARAMS,
            ModuleKind::Arp => &ARP_PARAMS,
            ModuleKind::Wavetable => &WAVETABLE_PARAMS,
            ModuleKind::Oscillator => &OSCILLATOR_PARAMS,
            ModuleKind::FmSynth => &FM_SYNTH_PARAMS,
            ModuleKind::Sampler => &SAMPLER_PARAMS,
            ModuleKind::Granular => &GRANULAR_PARAMS,
        }
    }
}

/// Port declarations of a built-in module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModulePorts {
    pub audio_inputs: &'static [usize],
    pub audio_outputs: &'static [usize],
    pub midi_inputs: usize,
    pub midi_outputs: usize,
}

/// Scaling between the normalized parameter value and its plain value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleParamScale {
    Linear,
    Logarithmic,
}

/// Display formatting of a module parameter's plain value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleParamFormat {
    Percent,
    Decibels,
    Hertz,
    Seconds,
    Semitones,
    Octaves,
    Degrees,
    MidiNote,
    Channel,
    /// Plain decimal multiplier displayed with an `x` suffix (e.g. `1.24x`).
    Multiplier,
    /// Whole number without unit suffix (counts, steps, fixed velocity 0..127).
    Integer,
    /// Plain decimal with two fraction digits and no unit suffix (`30.00`).
    Decimal,
    /// Stereo balance centered at `0` (`C`, `L 50`, `R 50`).
    Balance,
    /// Tuning offset in cents (`+12 ct`).
    Cents,
    /// Position scan speed in sample lengths per second (`+1.00x/s`).
    ScanRate,
    Enum(&'static EnumLabels),
    OnOff,
}

/// Bilingual fixed labels for a discrete module parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnumLabels {
    pub en: &'static [&'static str],
    pub fr: &'static [&'static str],
}

impl EnumLabels {
    pub fn labels(self, language: Language) -> &'static [&'static str] {
        match language {
            Language::En => self.en,
            Language::Fr => self.fr,
        }
    }
}

/// Static description of one module parameter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModuleParamDescriptor {
    pub id: ParamId,
    pub key: &'static str,
    pub title_en: &'static str,
    pub title_fr: &'static str,
    pub short_title_en: &'static str,
    pub short_title_fr: &'static str,
    pub units: &'static str,
    pub default_normalized: f32,
    pub step_count: i32,
    pub min_plain: f64,
    pub max_plain: f64,
    pub scale: ModuleParamScale,
    pub format: ModuleParamFormat,
}

impl ModuleParamDescriptor {
    /// Localized long parameter title in the active language.
    pub fn title(&self) -> &'static str {
        tr(self.title_en, self.title_fr)
    }

    /// Localized short parameter title in the active language.
    pub fn short_title(&self) -> &'static str {
        tr(self.short_title_en, self.short_title_fr)
    }

    /// Converts a normalized value (`0..=1`) into the plain value.
    pub fn normalized_to_plain(&self, normalized: f32) -> f64 {
        let normalized = sanitize_normalized(normalized);
        let plain = match self.scale {
            ModuleParamScale::Linear => {
                self.min_plain + (self.max_plain - self.min_plain) * normalized as f64
            }
            ModuleParamScale::Logarithmic if self.min_plain > 0.0 && self.max_plain > self.min_plain => {
                self.min_plain
                    * (self.max_plain / self.min_plain).powf(normalized as f64)
            }
            ModuleParamScale::Logarithmic => self.min_plain,
        };
        if self.step_count > 0 {
            plain.round().clamp(self.min_plain, self.max_plain)
        } else {
            plain.clamp(self.min_plain, self.max_plain)
        }
    }

    /// Converts a plain value to normalized `0..=1`.
    pub fn plain_to_normalized(&self, plain: f64) -> f32 {
        if !plain.is_finite() {
            return self.default_normalized;
        }
        let plain = plain.clamp(self.min_plain, self.max_plain);
        let normalized = match self.scale {
            ModuleParamScale::Linear => {
                let range = self.max_plain - self.min_plain;
                if range > 0.0 {
                    (plain - self.min_plain) / range
                } else {
                    0.0
                }
            }
            ModuleParamScale::Logarithmic if self.min_plain > 0.0 && self.max_plain > self.min_plain => {
                (plain / self.min_plain).ln() / (self.max_plain / self.min_plain).ln()
            }
            ModuleParamScale::Logarithmic => 0.0,
        };
        sanitize_normalized(normalized as f32)
    }

    /// Human-readable formatted value for `normalized`.
    pub fn display(&self, normalized: f32) -> String {
        let plain = self.normalized_to_plain(normalized);
        if let ModuleParamFormat::Enum(labels) = self.format {
            let labels = labels.labels(language());
            let index = (plain.round() as usize).min(labels.len().saturating_sub(1));
            return labels.get(index).copied().unwrap_or("").to_string();
        }
        match self.format {
            ModuleParamFormat::Percent => format!("{:.0} %", plain * 100.0),
            ModuleParamFormat::Decibels => {
                let plain = if plain.abs() < 0.05 { 0.0 } else { plain };
                format!("{plain:.1} dB")
            }
            ModuleParamFormat::Hertz => {
                if plain >= 1000.0 {
                    format!("{:.2} kHz", plain / 1000.0)
                } else if plain >= 10.0 {
                    if (plain - plain.round()).abs() < 0.05 {
                        format!("{plain:.0} Hz")
                    } else {
                        format!("{plain:.1} Hz")
                    }
                } else {
                    format!("{plain:.2} Hz")
                }
            }
            ModuleParamFormat::Seconds => {
                if plain >= 1.0 {
                    format!("{plain:.2} s")
                } else {
                    format!("{:.0} ms", plain * 1000.0)
                }
            }
            ModuleParamFormat::Semitones => {
                crate::tr_fmt!("{plain:+.0} semitones", "{plain:+.0} demi-tons")
            }
            ModuleParamFormat::Octaves => format!("{plain:+.0} oct."),
            ModuleParamFormat::Degrees => format!("{plain:.0}°"),
            ModuleParamFormat::MidiNote => midi_note_name(plain.round() as i32),
            ModuleParamFormat::Channel => {
                crate::tr_fmt!("Channel {:.0}", "Canal {:.0}", plain + 1.0)
            }
            ModuleParamFormat::Multiplier => format!("{plain:.2}x"),
            ModuleParamFormat::Cents => format!("{plain:+.0} ct"),
            ModuleParamFormat::ScanRate => format!("{plain:+.2}x/s"),
            ModuleParamFormat::Integer => format!("{plain:.0}"),
            ModuleParamFormat::Decimal => format!("{plain:.2}"),
            ModuleParamFormat::Balance => {
                if plain.abs() < 0.005 {
                    "C".to_string()
                } else if plain < 0.0 {
                    format!("L {:.0}", -plain * 100.0)
                } else {
                    format!("R {:.0}", plain * 100.0)
                }
            }
            ModuleParamFormat::OnOff => {
                if plain >= 0.5 {
                    tr("On", "Activé").to_string()
                } else {
                    tr("Off", "Désactivé").to_string()
                }
            }
            ModuleParamFormat::Enum(_) => String::new(),
        }
    }
}

/// Formats a MIDI note number as a note name with octave (MIDI 60 = `C4`).
pub fn midi_note_name(note: i32) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let note = note.clamp(0, 127);
    format!("{}{}", NAMES[(note % 12) as usize], note / 12 - 1)
}

/// Descriptor lookup for `kind`/`id`.
pub fn module_parameter_descriptor(kind: ModuleKind, id: ParamId) -> Option<&'static ModuleParamDescriptor> {
    kind.parameters().iter().find(|descriptor| descriptor.id == id)
}

/// Plain value of a module parameter.
pub fn module_parameter_plain(kind: ModuleKind, id: ParamId, normalized: f32) -> f64 {
    module_parameter_descriptor(kind, id)
        .map(|descriptor| descriptor.normalized_to_plain(normalized))
        .unwrap_or(0.0)
}

/// Normalized value for a plain module parameter value.
pub fn module_parameter_normalized(kind: ModuleKind, id: ParamId, plain: f64) -> f32 {
    module_parameter_descriptor(kind, id)
        .map(|descriptor| descriptor.plain_to_normalized(plain))
        .unwrap_or(0.0)
}

/// Formatted display string of a module parameter.
pub fn module_parameter_display(kind: ModuleKind, id: ParamId, normalized: f32) -> String {
    module_parameter_descriptor(kind, id)
        .map(|descriptor| descriptor.display(normalized))
        .unwrap_or_default()
}

#[inline]
fn sanitize_normalized(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn param(parameters: &[f32], id: ParamId) -> f32 {
    let Some(index) = id.checked_sub(1).map(|value| value as usize) else {
        return 0.0;
    };
    parameters
        .get(index)
        .copied()
        .map(sanitize_normalized)
        .unwrap_or(0.0)
}

#[inline]
fn discrete(parameters: &[f32], id: ParamId, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    let plain = param(parameters, id) * (count.saturating_sub(1)) as f32;
    (plain.round() as usize).min(count - 1)
}

#[inline]
fn toggle(parameters: &[f32], id: ParamId) -> bool {
    param(parameters, id) >= 0.5
}

const LFO_WAVEFORM_LABELS: EnumLabels = EnumLabels {
    en: &[
        "Sine",
        "Triangle",
        "Saw Up (Ramp)",
        "Saw Down (Reverse Ramp)",
        "Square (Pulse)",
        "Sample & Hold (S&H)",
        "Smooth Random / Noise",
    ],
    fr: &[
        "Sinus",
        "Triangle",
        "Dent de scie montante",
        "Dent de scie descendante",
        "Carrée (Pulse)",
        "Sample & Hold (S&H)",
        "Aléatoire lisse / Bruit",
    ],
};
const LFO_DIVISION_LABELS: EnumLabels = EnumLabels {
    en: &[
        "1/4", "1/8", "1/16", "1/2", "1 bar", "1/4T", "1/8T", "1/16T",
        "1/2.", "1/4.", "1/8.", "1/16.", "1 bar.",
        "1/32", "1/64", "1/32.", "1/64.", "1/32T", "1/64T",
    ],
    fr: &[
        "1/4", "1/8", "1/16", "1/2", "1 mesure", "1/4T", "1/8T", "1/16T",
        "1/2.", "1/4.", "1/8.", "1/16.", "1 mesure.",
        "1/32", "1/64", "1/32.", "1/64.", "1/32T", "1/64T",
    ],
};
/// Number of LFO polarity modes: `0` Negative, `1` Centered, `2` Positive.
pub const LFO_POLARITY_COUNT: usize = 3;
const LFO_POLARITY_LABELS: EnumLabels = EnumLabels {
    en: &["Negative", "Centered", "Positive"],
    fr: &["Négative", "Centrée", "Positive"],
};

/// Maps a raw LFO waveform sample (`-1..=1`) to the normalized modulation output (`0..=1`) for
/// the selected polarity mode (`0` Negative, `1` Centered, `2` Positive) and depth (`0..=1`).
///
/// - Negative: only below the 0.5 centre (`0.5 - 0.5 * u * depth`), moving down.
/// - Centered: bipolar around 0.5 (`0.5 + 0.5 * wave * depth`), moving both ways.
/// - Positive: only above the 0.5 centre (`0.5 + 0.5 * u * depth`), moving up.
pub fn lfo_polarity_output(polarity: usize, wave: f32, depth: f32) -> f32 {
    let wave = if wave.is_finite() {
        wave.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let depth = sanitize_normalized(depth);
    let unipolar = 0.5 + 0.5 * wave;
    let value = match polarity {
        0 => 0.5 - 0.5 * unipolar * depth,
        1 => 0.5 + 0.5 * wave * depth,
        _ => 0.5 + 0.5 * unipolar * depth,
    };
    sanitize_normalized(value)
}
const FILTER_TYPE_LABELS: EnumLabels = EnumLabels {
    en: &[
        "Low-pass",
        "High-pass",
        "Band-pass",
        "Notch",
        "Analog",
        "Dirty",
        "Ladder",
        "Digital",
        "Notch Blend",
        "BPN",
        "Diode",
        "Formant",
        "Comb",
        "Phaser",
        "Spectral / Custom",
    ],
    fr: &[
        "Passe-bas",
        "Passe-haut",
        "Passe-bande",
        "Coupe-bande",
        "Analogique",
        "Sale (Dirty)",
        "Ladder",
        "Numérique",
        "Notch Blend",
        "BPN",
        "Diode",
        "Formant",
        "Comb",
        "Phaser",
        "Spectral / Custom",
    ],
};
const FILTER_VOWEL_LABELS: EnumLabels = EnumLabels {
    en: &["A-O-I-E", "A-I-U-O"],
    fr: &["A-O-I-E", "A-I-U-O"],
};
const FILTER_DIODE_VARIANT_LABELS: EnumLabels = EnumLabels {
    en: &["Low shelf", "Low cut"],
    fr: &["Low shelf", "Low cut"],
};
const FILTER_PHASER_VARIANT_LABELS: EnumLabels = EnumLabels {
    en: &["Positive", "Negative"],
    fr: &["Positive", "Négative"],
};
const AUDIO_SIDECHAIN_DETECTION_LABELS: EnumLabels = EnumLabels {
    en: &["Peak", "RMS"],
    fr: &["Crête", "RMS"],
};
const FILTER_SLOPE_LABELS: EnumLabels = EnumLabels {
    en: &["12 dB", "24 dB"],
    fr: &["12 dB", "24 dB"],
};
const MIDI_SELECTOR_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["Filter", "Remap"],
    fr: &["Filtrer", "Remapper"],
};

const LFO_PARAMS: [ModuleParamDescriptor; 8] = [
    ModuleParamDescriptor {
        id: 1,
        key: "waveform",
        title_en: "Waveform",

        title_fr: "Forme d'onde",
        short_title_en: "Wave",
        short_title_fr: "Forme",
        units: "",
        default_normalized: 0.0,
        step_count: 6,
        min_plain: 0.0,
        max_plain: 6.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&LFO_WAVEFORM_LABELS),
    },
    ModuleParamDescriptor {
        id: 2,
        key: "sync",
        title_en: "Tempo sync",

        title_fr: "Synchronisation tempo",
        short_title_en: "Sync",
        short_title_fr: "Sync",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "frequency",
        title_en: "Frequency",

        title_fr: "Fréquence",
        short_title_en: "Freq.",
        short_title_fr: "Fréq.",
        units: "Hz",
        default_normalized: 0.638_78,
        step_count: 0,
        min_plain: 0.01,
        max_plain: 40.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Hertz,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "division",
        title_en: "Time division",

        title_fr: "Division rythmique",
        short_title_en: "Division",
        short_title_fr: "Division",
        units: "",
        default_normalized: 0.0,
        step_count: 18,
        min_plain: 0.0,
        max_plain: 18.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&LFO_DIVISION_LABELS),
    },
    ModuleParamDescriptor {
        id: 5,
        key: "phase",
        title_en: "Start phase",

        title_fr: "Phase de départ",
        short_title_en: "Phase",
        short_title_fr: "Phase",
        units: "",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "depth",
        title_en: "Amount",

        title_fr: "Profondeur",
        short_title_en: "Amount",
        short_title_fr: "Prof.",
        units: "",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "polarity",
        title_en: "Polarity",

        title_fr: "Polarité",
        short_title_en: "Polarity",
        short_title_fr: "Polarité",
        units: "",
        default_normalized: 0.5,
        step_count: 2,
        min_plain: 0.0,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&LFO_POLARITY_LABELS),
    },
    ModuleParamDescriptor {
        id: 8,
        key: "retrigger",
        title_en: "Note retrigger",

        title_fr: "Redéclenchement par note",
        short_title_en: "Retrig.",
        short_title_fr: "Retrig.",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
];

const ENVELOPE_PARAMS: [ModuleParamDescriptor; 7] = [
    ModuleParamDescriptor {
        id: 1,
        key: "attack",
        title_en: "Attack",

        title_fr: "Attaque",
        short_title_en: "Attack",
        short_title_fr: "Attaque",
        units: "s",
        default_normalized: 0.25,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 2,
        key: "decay",
        title_en: "Decay",

        title_fr: "Déclin",
        short_title_en: "Decay",
        short_title_fr: "Déclin",
        units: "s",
        default_normalized: 0.575_25,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "sustain",
        title_en: "Sustain",

        title_fr: "Maintien",
        short_title_en: "Sustain",
        short_title_fr: "Maintien",
        units: "",
        default_normalized: 0.7,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "release",
        title_en: "Release",

        title_fr: "Relâchement",
        short_title_en: "Release",
        short_title_fr: "Relâch.",
        units: "s",
        default_normalized: 0.575_25,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "attack_curve",
        title_en: "Attack curve",

        title_fr: "Courbe d'attaque",
        short_title_en: "Attack C",
        short_title_fr: "Courbe A",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "decay_curve",
        title_en: "Decay curve",

        title_fr: "Courbe de déclin",
        short_title_en: "Decay C",
        short_title_fr: "Courbe D",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "release_curve",
        title_en: "Release curve",

        title_fr: "Courbe de relâchement",
        short_title_en: "Release C",
        short_title_fr: "Courbe R",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
];

const STEP_SEQUENCER_DIRECTION_LABELS: EnumLabels = EnumLabels {
    en: &["Forward", "Reverse", "Ping-Pong", "Random"],
    fr: &["Avant", "Arrière", "Aller-retour", "Aléatoire"],
};

const STEP_SEQUENCER_PARAMS: [ModuleParamDescriptor; 7] = [
    ModuleParamDescriptor {
        id: 1,
        key: "rate",
        title_en: "Step rate",
        title_fr: "Rythme des pas",
        short_title_en: "Rate",
        short_title_fr: "Rythme",
        units: "",
        default_normalized: 2.0 / 18.0,
        step_count: 18,
        min_plain: 0.0,
        max_plain: 18.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&LFO_DIVISION_LABELS),
    },
    ModuleParamDescriptor {
        id: 2,
        key: "steps",
        title_en: "Steps",
        title_fr: "Pas",
        short_title_en: "Steps",
        short_title_fr: "Pas",
        units: "",
        default_normalized: 15.0 / 63.0,
        step_count: 63,
        min_plain: 1.0,
        max_plain: 64.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "direction",
        title_en: "Direction",
        title_fr: "Direction",
        short_title_en: "Direction",
        short_title_fr: "Direction",
        units: "",
        default_normalized: 0.0,
        step_count: 3,
        min_plain: 0.0,
        max_plain: 3.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&STEP_SEQUENCER_DIRECTION_LABELS),
    },
    ModuleParamDescriptor {
        id: 4,
        key: "smooth",
        title_en: "Smoothing",
        title_fr: "Lissage",
        short_title_en: "Smooth",
        short_title_fr: "Lissage",
        units: "",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "amount",
        title_en: "Amount",
        title_fr: "Profondeur",
        short_title_en: "Amount",
        short_title_fr: "Prof.",
        units: "",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "sync",
        title_en: "Tempo sync",
        title_fr: "Synchronisation tempo",
        short_title_en: "Sync",
        short_title_fr: "Sync",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "frequency",
        title_en: "Frequency",
        title_fr: "Fréquence",
        short_title_en: "Freq.",
        short_title_fr: "Frq.",
        units: "Hz",
        default_normalized: 0.638_78,
        step_count: 0,
        min_plain: 0.01,
        max_plain: 40.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Hertz,
    },
];

const AUDIO_SIDECHAIN_PARAMS: [ModuleParamDescriptor; 4] = [
    ModuleParamDescriptor {
        id: 1,
        key: "attack",
        title_en: "Attack",

        title_fr: "Attaque",
        short_title_en: "Attack",
        short_title_fr: "Attaque",
        units: "s",
        default_normalized: 0.333_333_3,
        step_count: 0,
        min_plain: 0.0005,
        max_plain: 0.5,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 2,
        key: "release",
        title_en: "Release",

        title_fr: "Relâchement",
        short_title_en: "Release",
        short_title_fr: "Relâch.",
        units: "s",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.005,
        max_plain: 5.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "gain",
        title_en: "Input gain",

        title_fr: "Gain d'entrée",
        short_title_en: "Gain",
        short_title_fr: "Gain",
        units: "dB",
        default_normalized: 0.714_285_7,
        step_count: 0,
        min_plain: -60.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decibels,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "detection",
        title_en: "Detection",

        title_fr: "Détection",
        short_title_en: "Detect",
        short_title_fr: "Détect.",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&AUDIO_SIDECHAIN_DETECTION_LABELS),
    },
];

const FILTER_PARAMS: [ModuleParamDescriptor; 12] = [
    ModuleParamDescriptor {
        id: 1,
        key: "type",
        title_en: "Type",

        title_fr: "Type",
        short_title_en: "Type",
        short_title_fr: "Type",
        units: "",
        default_normalized: 0.0,
        step_count: 14,
        min_plain: 0.0,
        max_plain: 14.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FILTER_TYPE_LABELS),
    },
    ModuleParamDescriptor {
        id: 2,
        key: "cutoff",
        title_en: "Cutoff frequency",

        title_fr: "Fréquence de coupure",
        short_title_en: "Freq.",
        short_title_fr: "Fréq.",
        units: "Hz",
        default_normalized: 0.566_32,
        step_count: 0,
        min_plain: 20.0,
        max_plain: 20_000.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Hertz,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "resonance",
        title_en: "Resonance",

        title_fr: "Résonance",
        short_title_en: "Reso.",
        short_title_fr: "Réso.",
        units: "",
        default_normalized: 0.093_95,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "slope",
        title_en: "Slope",

        title_fr: "Pente",
        short_title_en: "Slope",
        short_title_fr: "Pente",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FILTER_SLOPE_LABELS),
    },
    ModuleParamDescriptor {
        id: 5,
        key: "drive",
        title_en: "Drive",

        title_fr: "Drive",
        short_title_en: "Drive",
        short_title_fr: "Drive",
        units: "%",
        default_normalized: 0.2,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "morph",
        title_en: "Morph / X",

        title_fr: "Morph / X",
        short_title_en: "Morph",
        short_title_fr: "Morph",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "spread",
        title_en: "Spread / Y",

        title_fr: "Spread / Y",
        short_title_en: "Spread",
        short_title_fr: "Spread",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 8,
        key: "transpose",
        title_en: "Transpose",

        title_fr: "Transposition",
        short_title_en: "Transp.",
        short_title_fr: "Transp.",
        units: "st",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -24.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 9,
        key: "mix",
        title_en: "Mix",

        title_fr: "Mix",
        short_title_en: "Mix",
        short_title_fr: "Mix",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 10,
        key: "vowel",
        title_en: "Vowel set",

        title_fr: "Jeu de voyelles",
        short_title_en: "Vowels",
        short_title_fr: "Voyelles",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FILTER_VOWEL_LABELS),
    },
    ModuleParamDescriptor {
        id: 11,
        key: "diode_variant",
        title_en: "Diode mode",

        title_fr: "Mode diode",
        short_title_en: "Diode",
        short_title_fr: "Diode",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FILTER_DIODE_VARIANT_LABELS),
    },
    ModuleParamDescriptor {
        id: 12,
        key: "phaser_variant",
        title_en: "Phaser polarity",

        title_fr: "Polarité phaser",
        short_title_en: "Phase",
        short_title_fr: "Phase",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FILTER_PHASER_VARIANT_LABELS),
    },
];

const UTILITY_CHANNEL_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["Stereo", "Left", "Right", "Swap"],
    fr: &["Stéréo", "Gauche", "Droite", "Échange"],
};

const UTILITY_PARAMS: [ModuleParamDescriptor; 12] = [
    ModuleParamDescriptor {
        id: 1,
        key: "gain",
        title_en: "Gain",

        title_fr: "Gain",
        short_title_en: "Gain",
        short_title_fr: "Gain",
        units: "dB",
        default_normalized: 0.833_333_3,
        step_count: 0,
        min_plain: -60.0,
        max_plain: 12.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decibels,
    },
    ModuleParamDescriptor {
        id: 2,
        key: "balance",
        title_en: "Balance",

        title_fr: "Balance",
        short_title_en: "Balance",
        short_title_fr: "Balance",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -1.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Balance,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "phase_left",
        title_en: "Invert left phase",

        title_fr: "Inverser la phase gauche",
        short_title_en: "Ø L",
        short_title_fr: "Ø G",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "mono",
        title_en: "Mono",

        title_fr: "Passage en mono",
        short_title_en: "Mono",
        short_title_fr: "Mono",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "mute",
        title_en: "Mute",

        title_fr: "Mute",
        short_title_en: "Mute",
        short_title_fr: "Mute",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "phase_right",
        title_en: "Invert right phase",

        title_fr: "Inverser la phase droite",
        short_title_en: "Ø R",
        short_title_fr: "Ø D",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "channel_mode",
        title_en: "Channel mode",

        title_fr: "Mode de canal",
        short_title_en: "Mode",
        short_title_fr: "Mode",
        units: "",
        default_normalized: 0.0,
        step_count: 3,
        min_plain: 0.0,
        max_plain: 3.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&UTILITY_CHANNEL_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 8,
        key: "width",
        title_en: "Width",

        title_fr: "Largeur stéréo",
        short_title_en: "Width",
        short_title_fr: "Largeur",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 9,
        key: "bass_mono",
        title_en: "Bass mono",

        title_fr: "Basses mono",
        short_title_en: "Bass Mono",
        short_title_fr: "Basses mono",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 10,
        key: "bass_mono_frequency",
        title_en: "Bass mono frequency",

        title_fr: "Fréquence basses mono",
        short_title_en: "Freq.",
        short_title_fr: "Fréq.",
        units: "Hz",
        default_normalized: 0.380_211_2,
        step_count: 0,
        min_plain: 50.0,
        max_plain: 500.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Hertz,
    },
    ModuleParamDescriptor {
        id: 11,
        key: "bass_mono_audition",
        title_en: "Bass mono audition (listen to low band only)",

        title_fr: "Audition basses mono (écouter uniquement la bande basse)",
        short_title_en: "Audition",
        short_title_fr: "Audition",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 12,
        key: "dc_filter",
        title_en: "DC filter",

        title_fr: "Filtre DC",
        short_title_en: "DC",
        short_title_fr: "DC",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
];

const MIDI_CHANNEL_SELECTOR_PARAMS: [ModuleParamDescriptor; 3] = [
    ModuleParamDescriptor {
        id: 1,
        key: "mode",
        title_en: "Mode",

        title_fr: "Mode",
        short_title_en: "Mode",
        short_title_fr: "Mode",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&MIDI_SELECTOR_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 2,
        key: "remap_in",
        title_en: "Input channel (remap)",

        title_fr: "Canal d'entrée (remap)",
        short_title_en: "Input",
        short_title_fr: "Entrée",
        units: "",
        default_normalized: 0.0,
        step_count: 15,
        min_plain: 0.0,
        max_plain: 15.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Channel,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "remap_out",
        title_en: "Output channel (remap)",

        title_fr: "Canal de sortie (remap)",
        short_title_en: "Output",
        short_title_fr: "Sortie",
        units: "",
        default_normalized: 0.0,
        step_count: 15,
        min_plain: 0.0,
        max_plain: 15.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Channel,
    },
];

const MIDI_SPLITTER_PARAMS: [ModuleParamDescriptor; 1] = [ModuleParamDescriptor {
    id: 1,
    key: "rest_enabled",
    title_en: "Rest output enabled",

    title_fr: "Sortie « reste » activée",
    short_title_en: "Rest",
    short_title_fr: "Reste",
    units: "",
    default_normalized: 0.0,
    step_count: 1,
    min_plain: 0.0,
    max_plain: 1.0,
    scale: ModuleParamScale::Linear,
    format: ModuleParamFormat::OnOff,
}];

const MIDI_TRANSPOSE_VELOCITY_PARAMS: [ModuleParamDescriptor; 5] = [
    ModuleParamDescriptor {
        id: 1,
        key: "semitones",
        title_en: "Transpose (semitones)",

        title_fr: "Transposition (demi-tons)",
        short_title_en: "Semitones",
        short_title_fr: "Demi-tons",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -24.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 2,
        key: "octaves",
        title_en: "Transpose (octaves)",

        title_fr: "Transposition (octaves)",
        short_title_en: "Octaves",
        short_title_fr: "Octaves",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -4.0,
        max_plain: 4.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Octaves,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "key_min",
        title_en: "Min note",

        title_fr: "Touche minimale",
        short_title_en: "Min key",
        short_title_fr: "Clé min",
        units: "",
        default_normalized: 0.0,
        step_count: 127,
        min_plain: 0.0,
        max_plain: 127.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::MidiNote,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "key_max",
        title_en: "Max note",

        title_fr: "Touche maximale",
        short_title_en: "Max key",
        short_title_fr: "Clé max",
        units: "",
        default_normalized: 1.0,
        step_count: 127,
        min_plain: 0.0,
        max_plain: 127.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::MidiNote,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "velocity_curve",
        title_en: "Velocity curve",

        title_fr: "Courbe de vélocité",
        short_title_en: "Velocity",
        short_title_fr: "Vélocité",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
];

const ARP_RATE_LABELS: EnumLabels = EnumLabels {
    en: &[
        "8/1", "4/1", "2/1", "1/1", "1/2", "1/4", "1/8", "1/16", "1/32", "1/64", "1/128",
    ],
    fr: &[
        "8/1", "4/1", "2/1", "1/1", "1/2", "1/4", "1/8", "1/16", "1/32", "1/64", "1/128",
    ],
};
const ARP_TYPE_LABELS: EnumLabels = EnumLabels {
    en: &["Normal", "Dotted", "Triplet"],
    fr: &["Normal", "Pointé", "Triplet"],
};
const ARP_NOTE_ORDER_LABELS: EnumLabels = EnumLabels {
    en: &[
        "As Played",
        "Up",
        "Down",
        "Up->Down",
        "Up->Down 2",
        "Up->Down Oct",
        "Up-><-Down",
        "Up-><-Down Oct",
        "Down->Up",
        "Down->Up 2",
        "Down->Up Oct",
        "Down-><-Up",
        "Down-><-Up Oct",
        "Xross",
        "Random",
        "Random Once",
        "Random Oct",
        "Random Oct Once",
    ],
    fr: &[
        "Tel que joué",
        "Croissant",
        "Décroissant",
        "↑ puis ↓",
        "↑ puis ↓ (2)",
        "↑ puis ↓ / oct.",
        "↑↓ alterné",
        "↑↓ alterné / oct.",
        "↓ puis ↑",
        "↓ puis ↑ (2)",
        "↓ puis ↑ / oct.",
        "↓↑ alterné",
        "↓↑ alterné / oct.",
        "Croisé (X)",
        "Aléatoire",
        "Aléatoire fixe",
        "Aléatoire / oct.",
        "Aléatoire / oct. fixe",
    ],
};
const ARP_OCTAVE_ORDER_LABELS: EnumLabels = EnumLabels {
    en: &[
        "Up",
        "Down",
        "Up->Down",
        "Up->Down 2",
        "Down->Up",
        "Down->Up 2",
        "Random",
        "Random Once",
    ],
    fr: &[
        "Croissant",
        "Décroissant",
        "Croissant puis décroissant",
        "Croissant puis décroissant (2)",
        "Décroissant puis croissant",
        "Décroissant puis croissant (2)",
        "Aléatoire",
        "Aléatoire fixe",
    ],
};
const ARP_VELOCITY_MODE_LABELS: EnumLabels = EnumLabels {
    en: &[
        "As Played", "First", "Last", "Highest", "Lowest", "Average", "Fixed",
    ],
    fr: &[
        "Tel que joué",
        "Première",
        "Dernière",
        "Maximale",
        "Minimale",
        "Moyenne",
        "Fixe",
    ],
};

const ARP_PARAMS: [ModuleParamDescriptor; 22] = [
    ModuleParamDescriptor {
        id: 1,
        key: "rate",
        title_en: "Rate",
        title_fr: "Rythme",
        short_title_en: "Rate",
        short_title_fr: "Rythme",
        units: "",
        default_normalized: 7.0 / 10.0,
        step_count: 10,
        min_plain: 0.0,
        max_plain: 10.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&ARP_RATE_LABELS),
    },
    ModuleParamDescriptor {
        id: 2,
        key: "type",
        title_en: "Type",
        title_fr: "Type",
        short_title_en: "Type",
        short_title_fr: "Type",
        units: "",
        default_normalized: 0.0,
        step_count: 2,
        min_plain: 0.0,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&ARP_TYPE_LABELS),
    },
    ModuleParamDescriptor {
        id: 3,
        key: "note_order",
        title_en: "Note Order",
        title_fr: "Ordre des notes",
        short_title_en: "Note Order",
        short_title_fr: "Ordre des notes",
        units: "",
        default_normalized: 0.0,
        step_count: 17,
        min_plain: 0.0,
        max_plain: 17.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&ARP_NOTE_ORDER_LABELS),
    },
    ModuleParamDescriptor {
        id: 4,
        key: "octave_order",
        title_en: "Octave Order",
        title_fr: "Ordre des octaves",
        short_title_en: "Octave Order",
        short_title_fr: "Ordre des octaves",
        units: "",
        default_normalized: 0.0,
        step_count: 7,
        min_plain: 0.0,
        max_plain: 7.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&ARP_OCTAVE_ORDER_LABELS),
    },
    ModuleParamDescriptor {
        id: 5,
        key: "velocity_mode",
        title_en: "Velocity Mode",
        title_fr: "Mode de vélocité",
        short_title_en: "Velocity Mode",
        short_title_fr: "Mode vélocité",
        units: "",
        default_normalized: 0.0,
        step_count: 6,
        min_plain: 0.0,
        max_plain: 6.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&ARP_VELOCITY_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 6,
        key: "speed",
        title_en: "Speed",
        title_fr: "Vitesse",
        short_title_en: "Speed",
        short_title_fr: "Vitesse",
        units: "x",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.25,
        max_plain: 4.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Multiplier,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "octaves",
        title_en: "Octaves",
        title_fr: "Octaves",
        short_title_en: "Octaves",
        short_title_fr: "Octaves",
        units: "",
        default_normalized: 0.0,
        step_count: 4,
        min_plain: 1.0,
        max_plain: 5.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 8,
        key: "octaves_random",
        title_en: "Octaves randomization",
        title_fr: "Randomisation des octaves",
        short_title_en: "Oct. random",
        short_title_fr: "Oct. aléa.",
        units: "",
        default_normalized: 0.0,
        step_count: 4,
        min_plain: 0.0,
        max_plain: 4.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 9,
        key: "velocity",
        title_en: "Velocity",
        title_fr: "Vélocité",
        short_title_en: "Velocity",
        short_title_fr: "Vélocité",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -1.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 10,
        key: "velocity_random",
        title_en: "Velocity randomization",
        title_fr: "Randomisation de la vélocité",
        short_title_en: "Vel. random",
        short_title_fr: "Vél. aléa.",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 11,
        key: "gate",
        title_en: "Gate",
        title_fr: "Durée de note (Gate)",
        short_title_en: "Gate",
        short_title_fr: "Porte",
        units: "%",
        default_normalized: 0.497_487_44,
        step_count: 0,
        min_plain: 0.01,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 12,
        key: "gate_random",
        title_en: "Gate randomization",
        title_fr: "Randomisation du gate",
        short_title_en: "Gate random",
        short_title_fr: "Porte aléa.",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 13,
        key: "shift",
        title_en: "Shift",
        title_fr: "Décalage",
        short_title_en: "Shift",
        short_title_fr: "Décalage",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -0.5,
        max_plain: 0.5,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 14,
        key: "shift_random",
        title_en: "Shift randomization",
        title_fr: "Randomisation du décalage",
        short_title_en: "Shift random",
        short_title_fr: "Décal. aléa.",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 15,
        key: "swing",
        title_en: "Swing",
        title_fr: "Swing",
        short_title_en: "Swing",
        short_title_fr: "Swing",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 16,
        key: "swing_random",
        title_en: "Swing randomization",
        title_fr: "Randomisation du swing",
        short_title_en: "Swing random",
        short_title_fr: "Swing aléa.",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 17,
        key: "note_probability",
        title_en: "Note probability",
        title_fr: "Probabilité de note",
        short_title_en: "Note Prob.",
        short_title_fr: "Prob. note",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 18,
        key: "velocity_fixed",
        title_en: "Velocity Fixed",
        title_fr: "Vélocité fixe",
        short_title_en: "Velocity Fixed",
        short_title_fr: "Vélocité fixe",
        units: "",
        default_normalized: 100.0 / 127.0,
        step_count: 127,
        min_plain: 0.0,
        max_plain: 127.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 19,
        key: "transpose",
        title_en: "Transpose",
        title_fr: "Transposition",
        short_title_en: "Transpose",
        short_title_fr: "Transposition",
        units: "st",
        default_normalized: 0.5,
        step_count: 72,
        min_plain: -36.0,
        max_plain: 36.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 20,
        key: "rest",
        title_en: "Rest",
        title_fr: "Repos",
        short_title_en: "Rest",
        short_title_fr: "Repos",
        units: "",
        default_normalized: 0.0,
        step_count: 16,
        min_plain: 0.0,
        max_plain: 16.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 21,
        key: "restart",
        title_en: "Restart on note change",
        title_fr: "Redémarrer au changement de note",
        short_title_en: "Restart",
        short_title_fr: "Redémarrer",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 22,
        key: "latch",
        title_en: "Latch",
        title_fr: "Maintien (Latch)",
        short_title_en: "Latch",
        short_title_fr: "Maintien",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
];

const WAVETABLE_AMP_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["Analog", "Digital"],
    fr: &["Analogique", "Numérique"],
};

const WAVETABLE_PARAMS: [ModuleParamDescriptor; 16] = [
    ModuleParamDescriptor {
        id: 1,
        key: "pitch",
        title_en: "Pitch",
        title_fr: "Hauteur",
        short_title_en: "Pitch",
        short_title_fr: "Hauteur",
        units: "st",
        default_normalized: 0.5,
        step_count: 48,
        min_plain: -24.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 2,
        key: "octave",
        title_en: "Octave",
        title_fr: "Octave",
        short_title_en: "Octave",
        short_title_fr: "Octave",
        units: "oct",
        default_normalized: 0.5,
        step_count: 8,
        min_plain: -4.0,
        max_plain: 4.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Octaves,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "level",
        title_en: "Level",
        title_fr: "Niveau",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "pan",
        title_en: "Pan",
        title_fr: "Panoramique",
        short_title_en: "Pan",
        short_title_fr: "Pan",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -1.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Balance,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "wavetable_position",
        title_en: "Wavetable position",
        title_fr: "Position wavetable",
        short_title_en: "WT Pos",
        short_title_fr: "Pos WT",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "unison_voices",
        title_en: "Unison voices",
        title_fr: "Voix unison",
        short_title_en: "Voices",
        short_title_fr: "Voix",
        units: "",
        default_normalized: 0.0,
        step_count: 15,
        min_plain: 1.0,
        max_plain: 16.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "unison_detune",
        title_en: "Unison detune",
        title_fr: "Désaccord unison",
        short_title_en: "Detune",
        short_title_fr: "Désaccord",
        units: "%",
        default_normalized: 0.2,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 8,
        key: "phase",
        title_en: "Phase",
        title_fr: "Phase",
        short_title_en: "Phase",
        short_title_fr: "Phase",
        units: "°",
        default_normalized: 0.0,
        step_count: 360,
        min_plain: 0.0,
        max_plain: 360.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Degrees,
    },
    ModuleParamDescriptor {
        id: 9,
        key: "phase_spread",
        title_en: "Phase spread",
        title_fr: "Dispersion de phase",
        short_title_en: "Spread",
        short_title_fr: "Dispersion",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 10,
        key: "amp_attack",
        title_en: "Amp attack",
        title_fr: "Attaque ampli",
        short_title_en: "A",
        short_title_fr: "A",
        units: "s",
        default_normalized: 0.175,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 11,
        key: "amp_decay",
        title_en: "Amp decay",
        title_fr: "Déclin ampli",
        short_title_en: "D",
        short_title_fr: "D",
        units: "s",
        default_normalized: 0.545,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 12,
        key: "amp_sustain",
        title_en: "Amp sustain",
        title_fr: "Maintien ampli",
        short_title_en: "S",
        short_title_fr: "S",
        units: "%",
        default_normalized: 0.75,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 13,
        key: "amp_release",
        title_en: "Amp release",
        title_fr: "Relâchement ampli",
        short_title_en: "R",
        short_title_fr: "R",
        units: "s",
        default_normalized: 0.425,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 14,
        key: "amp_velocity",
        title_en: "Velocity sensitivity",
        title_fr: "Sensibilité à la vélocité",
        short_title_en: "Vel",
        short_title_fr: "Vel",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 15,
        key: "amp_gain",
        title_en: "Amp gain",
        title_fr: "Gain ampli",
        short_title_en: "Gain",
        short_title_fr: "Gain",
        units: "dB",
        default_normalized: 0.833_333_3,
        step_count: 0,
        min_plain: -60.0,
        max_plain: 12.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decibels,
    },
    ModuleParamDescriptor {
        id: 16,
        key: "amp_eg_mode",
        title_en: "Amp EG mode",
        title_fr: "Mode enveloppe ampli",
        short_title_en: "EG mode",
        short_title_fr: "Mode EG",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&WAVETABLE_AMP_MODE_LABELS),
    },
];

const OSCILLATOR_WAVEFORM_LABELS: EnumLabels = EnumLabels {
    en: &["Sine", "Triangle", "Saw", "Square"],
    fr: &["Sinus", "Triangle", "Dent de scie", "Carré"],
};

const OSCILLATOR_MODULATION_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["Phase (PM)", "Frequency (FM)"],
    fr: &["Phase (PM)", "Fréquence (FM)"],
};

const OSCILLATOR_PARAMS: [ModuleParamDescriptor; 20] = [
    ModuleParamDescriptor {
        id: 1,
        key: "waveform",
        title_en: "Waveform",
        title_fr: "Forme d'onde",
        short_title_en: "Wave",
        short_title_fr: "Onde",
        units: "",
        default_normalized: 0.0,
        step_count: 3,
        min_plain: 0.0,
        max_plain: 3.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&OSCILLATOR_WAVEFORM_LABELS),
    },
    ModuleParamDescriptor {
        id: 2,
        key: "pitch",
        title_en: "Pitch",
        title_fr: "Hauteur",
        short_title_en: "Pitch",
        short_title_fr: "Hauteur",
        units: "st",
        default_normalized: 0.5,
        step_count: 48,
        min_plain: -24.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "glide",
        title_en: "Glide",
        title_fr: "Glide",
        short_title_en: "Glide",
        short_title_fr: "Glide",
        units: "s",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "pitch_bend_range",
        title_en: "Pitch bend range",
        title_fr: "Plage de pitch bend",
        short_title_en: "Bend",
        short_title_fr: "Bend",
        units: "st",
        default_normalized: 2.0 / 24.0,
        step_count: 24,
        min_plain: 0.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "fm_depth",
        title_en: "FM / PM depth",
        title_fr: "Profondeur FM / PM",
        short_title_en: "FM Depth",
        short_title_fr: "Prof. FM",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "fm_mode",
        title_en: "FM / PM mode",
        title_fr: "Mode FM / PM",
        short_title_en: "Mode",
        short_title_fr: "Mode",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&OSCILLATOR_MODULATION_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 7,
        key: "level",
        title_en: "Level",
        title_fr: "Niveau",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 0.75,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 8,
        key: "pan",
        title_en: "Pan",
        title_fr: "Panoramique",
        short_title_en: "Pan",
        short_title_fr: "Pan",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -1.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Balance,
    },
    ModuleParamDescriptor {
        id: 9,
        key: "octave",
        title_en: "Octave",
        title_fr: "Octave",
        short_title_en: "Octave",
        short_title_fr: "Octave",
        units: "oct",
        default_normalized: 0.5,
        step_count: 8,
        min_plain: -4.0,
        max_plain: 4.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Octaves,
    },
    ModuleParamDescriptor {
        id: 10,
        key: "unison_voices",
        title_en: "Unison voices",
        title_fr: "Voix unison",
        short_title_en: "Voices",
        short_title_fr: "Voix",
        units: "",
        default_normalized: 0.0,
        step_count: 15,
        min_plain: 1.0,
        max_plain: 16.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 11,
        key: "unison_detune",
        title_en: "Unison detune",
        title_fr: "Désaccord unison",
        short_title_en: "Detune",
        short_title_fr: "Désaccord",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 12,
        key: "phase",
        title_en: "Phase",
        title_fr: "Phase",
        short_title_en: "Phase",
        short_title_fr: "Phase",
        units: "°",
        default_normalized: 0.0,
        step_count: 360,
        min_plain: 0.0,
        max_plain: 360.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Degrees,
    },
    ModuleParamDescriptor {
        id: 13,
        key: "phase_spread",
        title_en: "Phase spread",
        title_fr: "Dispersion de phase",
        short_title_en: "Spread",
        short_title_fr: "Dispersion",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 14,
        key: "amp_attack",
        title_en: "Amp attack",
        title_fr: "Attaque ampli",
        short_title_en: "A",
        short_title_fr: "A",
        units: "s",
        default_normalized: 0.211_274_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 15,
        key: "amp_decay",
        title_en: "Amp decay",
        title_fr: "Déclin ampli",
        short_title_en: "D",
        short_title_fr: "D",
        units: "s",
        default_normalized: 0.580_554_8,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 16,
        key: "amp_sustain",
        title_en: "Amp sustain",
        title_fr: "Maintien ampli",
        short_title_en: "S",
        short_title_fr: "S",
        units: "%",
        default_normalized: 0.43,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 17,
        key: "amp_release",
        title_en: "Amp release",
        title_fr: "Relâchement ampli",
        short_title_en: "R",
        short_title_fr: "R",
        units: "s",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 18,
        key: "amp_velocity",
        title_en: "Velocity sensitivity",
        title_fr: "Sensibilité à la vélocité",
        short_title_en: "Vel",
        short_title_fr: "Vel",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 19,
        key: "amp_gain",
        title_en: "Amp gain",
        title_fr: "Gain ampli",
        short_title_en: "Gain",
        short_title_fr: "Gain",
        units: "dB",
        default_normalized: 0.833_333_3,
        step_count: 0,
        min_plain: -60.0,
        max_plain: 12.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decibels,
    },
    ModuleParamDescriptor {
        id: 20,
        key: "amp_eg_mode",
        title_en: "Amp EG mode",
        title_fr: "Mode enveloppe ampli",
        short_title_en: "EG mode",
        short_title_fr: "Mode EG",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&WAVETABLE_AMP_MODE_LABELS),
    },
];

const FM_ALGORITHM_LABELS: EnumLabels = EnumLabels {
    en: &[
        "Alg 1", "Alg 2", "Alg 3", "Alg 4", "Alg 5", "Alg 6", "Alg 7", "Alg 8", "Custom",
    ],
    fr: &[
        "Alg 1", "Alg 2", "Alg 3", "Alg 4", "Alg 5", "Alg 6", "Alg 7", "Alg 8", "Personnalisé",
    ],
};

const FM_EG_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["Analog", "Digital"],
    fr: &["Analogique", "Numérique"],
};

const FM_OPERATOR_SOURCE_LABELS: EnumLabels = EnumLabels {
    en: &["Analog", "Wavetable"],
    fr: &["Analogique", "Wavetable"],
};

const FM_OPERATOR_WAVEFORM_LABELS: EnumLabels = EnumLabels {
    en: &[
        "Sine",
        "Parabol",
        "Triangle",
        "Square",
        "Sawtooth",
        "Soft Square",
        "Soft Tristate",
        "Short Tristate",
        "PWM Ramp Mod",
        "1+3+5 Square",
        "1+2+3 Saw",
        "1+2",
        "1+3",
        "1+4",
        "1+5",
        "1+6",
        "1+7",
        "1+8",
        "2nd Formant",
        "3rd Formant",
        "4th Formant",
        "5th Formant",
        "6th Formant",
        "8th Formant",
        "10th Formant",
        "TX Wave 2",
        "TX Wave 3",
        "TX Wave 4",
        "TX Wave 5",
        "TX Wave 6",
        "TX Wave 7",
        "TX Wave 8",
    ],
    fr: &[
        "Sinus",
        "Parabole",
        "Triangle",
        "Carré",
        "Dent de scie",
        "Carré doux",
        "Tristate doux",
        "Tristate court",
        "Rampe PWM mod.",
        "Carré 1+3+5",
        "Dent de scie 1+2+3",
        "1+2",
        "1+3",
        "1+4",
        "1+5",
        "1+6",
        "1+7",
        "1+8",
        "2e formant",
        "3e formant",
        "4e formant",
        "5e formant",
        "6e formant",
        "8e formant",
        "10e formant",
        "Onde TX 2",
        "Onde TX 3",
        "Onde TX 4",
        "Onde TX 5",
        "Onde TX 6",
        "Onde TX 7",
        "Onde TX 8",
    ],
};

/// Number of operators of the FM Synth module.
pub const FM_OPERATOR_COUNT: usize = 4;
/// Number of preset FM algorithms (indices `0..FM_PRESET_ALGORITHM_COUNT`).
pub const FM_PRESET_ALGORITHM_COUNT: usize = 8;
/// Number of selectable FM algorithms including the custom routing matrix at index 8.
pub const FM_ALGORITHM_COUNT: usize = FM_PRESET_ALGORITHM_COUNT + 1;
/// Algorithm index of the user-defined routing matrix.
pub const FM_CUSTOM_ALGORITHM_INDEX: usize = FM_PRESET_ALGORITHM_COUNT;
/// Maximum modulation index (radians) reached at 100 % operator level.
const FM_MOD_INDEX_MAX: f32 = 4.0;
/// Maximum feedback depth (radians) reached at 100 % feedback.
const FM_FEEDBACK_MAX: f32 = 1.5;

/// Global parameter ids of the FM Synth module.
pub const FM_PARAM_ALGORITHM: ParamId = 1;
pub const FM_PARAM_PITCH: ParamId = 2;
pub const FM_PARAM_OCTAVE: ParamId = 3;
pub const FM_PARAM_LEVEL: ParamId = 4;
pub const FM_PARAM_PAN: ParamId = 5;
pub const FM_PARAM_BEND: ParamId = 6;
pub const FM_PARAM_FEEDBACK: ParamId = 7;
pub const FM_PARAM_VELOCITY: ParamId = 8;
pub const FM_PARAM_GAIN: ParamId = 9;
pub const FM_PARAM_EG_MODE: ParamId = 10;
/// First parameter id of operator 1; each operator owns `FM_OP_PARAM_STRIDE` consecutive ids.
pub const FM_OP_PARAM_BASE: ParamId = 11;
pub const FM_OP_PARAM_STRIDE: ParamId = 7;
/// Offsets of the per-operator parameters relative to [`fm_operator_parameter_id`].
pub const FM_OP_RATIO: usize = 0;
pub const FM_OP_FINE: usize = 1;
pub const FM_OP_LEVEL: usize = 2;
pub const FM_OP_ATTACK: usize = 3;
pub const FM_OP_DECAY: usize = 4;
pub const FM_OP_SUSTAIN: usize = 5;
pub const FM_OP_RELEASE: usize = 6;

/// Parameter id of `offset` of `operator` (`0..4`).
pub const fn fm_operator_parameter_id(operator: usize, offset: usize) -> ParamId {
    FM_OP_PARAM_BASE + operator as ParamId * FM_OP_PARAM_STRIDE + offset as ParamId
}

/// Number of selectable operator waveforms.
pub const FM_WAVEFORM_COUNT: usize = 32;
/// Number of samples in one precomputed operator waveform frame.
pub const FM_WAVEFORM_SIZE: usize = 2048;
/// First parameter id of the per-operator waveform selectors (OP1..OP4).
pub const FM_WAVEFORM_PARAM_BASE: ParamId = 39;
/// Parameter id of the waveform selector of `operator` (`0..4`).
pub const fn fm_operator_waveform_id(operator: usize) -> ParamId {
    FM_WAVEFORM_PARAM_BASE + operator as ParamId
}

/// Global amplitude/VCA envelope parameters (ADSR + EG mode) of the FM Synth module.
pub const FM_PARAM_AMP_ATTACK: ParamId = 43;
pub const FM_PARAM_AMP_DECAY: ParamId = 44;
pub const FM_PARAM_AMP_SUSTAIN: ParamId = 45;
pub const FM_PARAM_AMP_RELEASE: ParamId = 46;
pub const FM_PARAM_AMP_EG_MODE: ParamId = 47;
/// First parameter id of the per-operator custom routing masks (4 bits per operator).
pub const FM_CUSTOM_EDGES_BASE: ParamId = 48;
/// First parameter id of the per-operator custom output/carrier toggles.
pub const FM_CUSTOM_OUT_BASE: ParamId = 52;
/// First parameter id of the per-operator enable toggles.
pub const FM_OPERATOR_ENABLE_BASE: ParamId = 56;
/// Custom modulation target mask of `operator` (`0..4`, bits 0..3 = target OP1..OP4).
pub const fn fm_operator_edges_id(operator: usize) -> ParamId {
    FM_CUSTOM_EDGES_BASE + operator as ParamId
}
/// Custom output/carrier toggle of `operator` (`0..4`).
pub const fn fm_operator_out_id(operator: usize) -> ParamId {
    FM_CUSTOM_OUT_BASE + operator as ParamId
}
/// Enable toggle of `operator` (`0..4`).
pub const fn fm_operator_enable_id(operator: usize) -> ParamId {
    FM_OPERATOR_ENABLE_BASE + operator as ParamId
}
/// First parameter id of the per-operator source mode toggles (`0` = Analog, `1` = Wavetable).
pub const FM_OPERATOR_MODE_BASE: ParamId = 60;
/// First parameter id of the per-operator wavetable position knobs (`0..=1`).
pub const FM_OPERATOR_WT_POS_BASE: ParamId = 64;
/// Source mode of `operator` (`0..4`): `0` = Analog waveforms, `1` = Wavetable.
pub const fn fm_operator_mode_id(operator: usize) -> ParamId {
    FM_OPERATOR_MODE_BASE + operator as ParamId
}
/// Wavetable frame position knob of `operator` (`0..4`).
pub const fn fm_operator_wt_pos_id(operator: usize) -> ParamId {
    FM_OPERATOR_WT_POS_BASE + operator as ParamId
}

/// Topology of one FM Synth algorithm. Operator indices are `0..=3` (OP1..OP4).
#[derive(Debug, Clone, Copy)]
pub struct FmAlgorithm {
    /// `(modulator, target)` edges; modulators are evaluated before their targets.
    pub edges: &'static [(u8, u8)],
    /// Bitmask of carriers (their output is summed to the audio output).
    pub carriers: u8,
    /// Evaluation order of the four operators (modulators first).
    pub order: [u8; FM_OPERATOR_COUNT],
    /// Diagram depth from the carriers (`0` = carrier, higher = further upstream).
    pub depth: [u8; FM_OPERATOR_COUNT],
}

/// Computes an evaluation order for custom modulation target masks (modulators before their
/// targets). Returns `None` when the routing graph contains a cycle.
pub fn fm_custom_order(edges: [u8; FM_OPERATOR_COUNT]) -> Option<[u8; FM_OPERATOR_COUNT]> {
    let mut indegree = [0u8; FM_OPERATOR_COUNT];
    for (from, &mask) in edges.iter().enumerate() {
        for (to, degree) in indegree.iter_mut().enumerate() {
            if from != to && mask & (1u8 << to) != 0 {
                *degree += 1;
            }
        }
    }
    let mut order = [0u8; FM_OPERATOR_COUNT];
    let mut written = 0usize;
    let mut used = [false; FM_OPERATOR_COUNT];
    while written < FM_OPERATOR_COUNT {
        let op = (0..FM_OPERATOR_COUNT).find(|&op| !used[op] && indegree[op] == 0)?;
        used[op] = true;
        order[written] = op as u8;
        written += 1;
        let mask = edges[op];
        for (to, degree) in indegree.iter_mut().enumerate() {
            if op != to && mask & (1u8 << to) != 0 {
                *degree = degree.saturating_sub(1);
            }
        }
    }
    Some(order)
}

/// The eight preset 4-operator FM algorithms offered by the FM Synth module.
pub const FM_ALGORITHMS: [FmAlgorithm; FM_PRESET_ALGORITHM_COUNT] = [
    // 1: 4 -> 3 -> 2 -> 1 (one carrier, four-level stack).
    FmAlgorithm {
        edges: &[(3, 2), (2, 1), (1, 0)],
        carriers: 0b0001,
        order: [3, 2, 1, 0],
        depth: [0, 1, 2, 3],
    },
    // 2: 4 -> 3 -> 2 -> 1 with a branch 3 -> 1.
    FmAlgorithm {
        edges: &[(3, 2), (2, 1), (1, 0), (2, 0)],
        carriers: 0b0001,
        order: [3, 2, 1, 0],
        depth: [0, 1, 2, 3],
    },
    // 3: two parallel stacks 4 -> 3 and 2 -> 1 (two carriers).
    FmAlgorithm {
        edges: &[(3, 2), (1, 0)],
        carriers: 0b0101,
        order: [3, 1, 2, 0],
        depth: [0, 1, 0, 1],
    },
    // 4: crossed twin stack: 4 modulates 3 and 1, 2 modulates 1.
    FmAlgorithm {
        edges: &[(3, 2), (3, 0), (1, 0)],
        carriers: 0b0101,
        order: [3, 1, 2, 0],
        depth: [0, 1, 0, 1],
    },
    // 5: fan: 4, 3 and 2 all modulate carrier 1.
    FmAlgorithm {
        edges: &[(3, 0), (2, 0), (1, 0)],
        carriers: 0b0001,
        order: [3, 2, 1, 0],
        depth: [0, 1, 1, 1],
    },
    // 6: stack 4 -> 3 -> 1 plus a pure sine carrier 2.
    FmAlgorithm {
        edges: &[(3, 2), (2, 0)],
        carriers: 0b0011,
        order: [3, 2, 1, 0],
        depth: [0, 0, 1, 2],
    },
    // 7: shared modulator 4 -> 1 and 4 -> 2, plus 3 -> 2 (two carriers).
    FmAlgorithm {
        edges: &[(3, 0), (3, 1), (2, 1)],
        carriers: 0b0011,
        order: [3, 2, 1, 0],
        depth: [0, 0, 1, 1],
    },
    // 8: carrier 1 is a pure sine; carrier 2 is modulated by 3 and 4.
    FmAlgorithm {
        edges: &[(3, 1), (2, 1)],
        carriers: 0b0011,
        order: [3, 2, 1, 0],
        depth: [0, 0, 1, 1],
    },
];

const FM_SYNTH_PARAMS: [ModuleParamDescriptor; 67] = [
    ModuleParamDescriptor {
        id: 1,
        key: "algorithm",
        title_en: "Algorithm",
        title_fr: "Algorithme",
        short_title_en: "Algo",
        short_title_fr: "Algo",
        units: "",
        default_normalized: 1.0,
        step_count: 8,
        min_plain: 0.0,
        max_plain: 8.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_ALGORITHM_LABELS),
    },
    ModuleParamDescriptor {
        id: 2,
        key: "pitch",
        title_en: "Pitch",
        title_fr: "Hauteur",
        short_title_en: "Pitch",
        short_title_fr: "Hauteur",
        units: "st",
        default_normalized: 0.5,
        step_count: 48,
        min_plain: -24.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "octave",
        title_en: "Octave",
        title_fr: "Octave",
        short_title_en: "Octave",
        short_title_fr: "Octave",
        units: "oct",
        default_normalized: 0.5,
        step_count: 8,
        min_plain: -4.0,
        max_plain: 4.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Octaves,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "level",
        title_en: "Level",
        title_fr: "Niveau",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 0.75,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "pan",
        title_en: "Pan",
        title_fr: "Panoramique",
        short_title_en: "Pan",
        short_title_fr: "Pan",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -1.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Balance,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "pitch_bend_range",
        title_en: "Pitch bend range",
        title_fr: "Plage de pitch bend",
        short_title_en: "Bend",
        short_title_fr: "Bend",
        units: "st",
        default_normalized: 0.083_333_336,
        step_count: 24,
        min_plain: 0.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "feedback",
        title_en: "Feedback",
        title_fr: "Rétroaction",
        short_title_en: "Feedback",
        short_title_fr: "Feedback",
        units: "%",
        default_normalized: 0.15,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 8,
        key: "velocity",
        title_en: "Velocity sensitivity",
        title_fr: "Sensibilité à la vélocité",
        short_title_en: "Vel",
        short_title_fr: "Vel",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 9,
        key: "gain",
        title_en: "Gain",
        title_fr: "Gain",
        short_title_en: "Gain",
        short_title_fr: "Gain",
        units: "dB",
        default_normalized: 0.833_333_3,
        step_count: 0,
        min_plain: -60.0,
        max_plain: 12.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decibels,
    },
    ModuleParamDescriptor {
        id: 10,
        key: "eg_mode",
        title_en: "EG mode",
        title_fr: "Mode enveloppe",
        short_title_en: "EG mode",
        short_title_fr: "Mode EG",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_EG_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 11,
        key: "op1_ratio",
        title_en: "OP1 ratio",
        title_fr: "Ratio OP1",
        short_title_en: "Ratio",
        short_title_fr: "Ratio",
        units: "",
        default_normalized: 0.333_333_34,
        step_count: 0,
        min_plain: 0.25,
        max_plain: 16.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Multiplier,
    },
    ModuleParamDescriptor {
        id: 12,
        key: "op1_fine",
        title_en: "OP1 fine tune",
        title_fr: "Accord fin OP1",
        short_title_en: "Fine",
        short_title_fr: "Fine",
        units: "ct",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -100.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Cents,
    },
    ModuleParamDescriptor {
        id: 13,
        key: "op1_level",
        title_en: "OP1 level",
        title_fr: "Niveau OP1",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 14,
        key: "op1_attack",
        title_en: "OP1 attack",
        title_fr: "Attaque OP1",
        short_title_en: "A",
        short_title_fr: "A",
        units: "s",
        default_normalized: 0.174_742_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 15,
        key: "op1_decay",
        title_en: "OP1 decay",
        title_fr: "Déclin OP1",
        short_title_en: "D",
        short_title_fr: "D",
        units: "s",
        default_normalized: 0.599_485,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 16,
        key: "op1_sustain",
        title_en: "OP1 sustain",
        title_fr: "Maintien OP1",
        short_title_en: "S",
        short_title_fr: "S",
        units: "%",
        default_normalized: 0.7,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 17,
        key: "op1_release",
        title_en: "OP1 release",
        title_fr: "Relâchement OP1",
        short_title_en: "R",
        short_title_fr: "R",
        units: "s",
        default_normalized: 0.575_257_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 18,
        key: "op2_ratio",
        title_en: "OP2 ratio",
        title_fr: "Ratio OP2",
        short_title_en: "Ratio",
        short_title_fr: "Ratio",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.25,
        max_plain: 16.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Multiplier,
    },
    ModuleParamDescriptor {
        id: 19,
        key: "op2_fine",
        title_en: "OP2 fine tune",
        title_fr: "Accord fin OP2",
        short_title_en: "Fine",
        short_title_fr: "Fine",
        units: "ct",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -100.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Cents,
    },
    ModuleParamDescriptor {
        id: 20,
        key: "op2_level",
        title_en: "OP2 level",
        title_fr: "Niveau OP2",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 0.45,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 21,
        key: "op2_attack",
        title_en: "OP2 attack",
        title_fr: "Attaque OP2",
        short_title_en: "A",
        short_title_fr: "A",
        units: "s",
        default_normalized: 0.174_742_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 22,
        key: "op2_decay",
        title_en: "OP2 decay",
        title_fr: "Déclin OP2",
        short_title_en: "D",
        short_title_fr: "D",
        units: "s",
        default_normalized: 0.599_485,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 23,
        key: "op2_sustain",
        title_en: "OP2 sustain",
        title_fr: "Maintien OP2",
        short_title_en: "S",
        short_title_fr: "S",
        units: "%",
        default_normalized: 0.7,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 24,
        key: "op2_release",
        title_en: "OP2 release",
        title_fr: "Relâchement OP2",
        short_title_en: "R",
        short_title_fr: "R",
        units: "s",
        default_normalized: 0.575_257_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 25,
        key: "op3_ratio",
        title_en: "OP3 ratio",
        title_fr: "Ratio OP3",
        short_title_en: "Ratio",
        short_title_fr: "Ratio",
        units: "",
        default_normalized: 0.333_333_34,
        step_count: 0,
        min_plain: 0.25,
        max_plain: 16.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Multiplier,
    },
    ModuleParamDescriptor {
        id: 26,
        key: "op3_fine",
        title_en: "OP3 fine tune",
        title_fr: "Accord fin OP3",
        short_title_en: "Fine",
        short_title_fr: "Fine",
        units: "ct",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -100.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Cents,
    },
    ModuleParamDescriptor {
        id: 27,
        key: "op3_level",
        title_en: "OP3 level",
        title_fr: "Niveau OP3",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 0.3,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 28,
        key: "op3_attack",
        title_en: "OP3 attack",
        title_fr: "Attaque OP3",
        short_title_en: "A",
        short_title_fr: "A",
        units: "s",
        default_normalized: 0.174_742_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 29,
        key: "op3_decay",
        title_en: "OP3 decay",
        title_fr: "Déclin OP3",
        short_title_en: "D",
        short_title_fr: "D",
        units: "s",
        default_normalized: 0.599_485,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 30,
        key: "op3_sustain",
        title_en: "OP3 sustain",
        title_fr: "Maintien OP3",
        short_title_en: "S",
        short_title_fr: "S",
        units: "%",
        default_normalized: 0.7,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 31,
        key: "op3_release",
        title_en: "OP3 release",
        title_fr: "Relâchement OP3",
        short_title_en: "R",
        short_title_fr: "R",
        units: "s",
        default_normalized: 0.575_257_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 32,
        key: "op4_ratio",
        title_en: "OP4 ratio",
        title_fr: "Ratio OP4",
        short_title_en: "Ratio",
        short_title_fr: "Ratio",
        units: "",
        default_normalized: 0.59749375,
        step_count: 0,
        min_plain: 0.25,
        max_plain: 16.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Multiplier,
    },
    ModuleParamDescriptor {
        id: 33,
        key: "op4_fine",
        title_en: "OP4 fine tune",
        title_fr: "Accord fin OP4",
        short_title_en: "Fine",
        short_title_fr: "Fine",
        units: "ct",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -100.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Cents,
    },
    ModuleParamDescriptor {
        id: 34,
        key: "op4_level",
        title_en: "OP4 level",
        title_fr: "Niveau OP4",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 0.2,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 35,
        key: "op4_attack",
        title_en: "OP4 attack",
        title_fr: "Attaque OP4",
        short_title_en: "A",
        short_title_fr: "A",
        units: "s",
        default_normalized: 0.174_742_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 36,
        key: "op4_decay",
        title_en: "OP4 decay",
        title_fr: "Déclin OP4",
        short_title_en: "D",
        short_title_fr: "D",
        units: "s",
        default_normalized: 0.599_485,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 37,
        key: "op4_sustain",
        title_en: "OP4 sustain",
        title_fr: "Maintien OP4",
        short_title_en: "S",
        short_title_fr: "S",
        units: "%",
        default_normalized: 0.7,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 38,
        key: "op4_release",
        title_en: "OP4 release",
        title_fr: "Relâchement OP4",
        short_title_en: "R",
        short_title_fr: "R",
        units: "s",
        default_normalized: 0.575_257_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 39,
        key: "op1_waveform",
        title_en: "OP1 waveform",
        title_fr: "Forme d'onde OP1",
        short_title_en: "Wave",
        short_title_fr: "Onde",
        units: "",
        default_normalized: 0.0,
        step_count: 31,
        min_plain: 0.0,
        max_plain: 31.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_OPERATOR_WAVEFORM_LABELS),
    },
    ModuleParamDescriptor {
        id: 40,
        key: "op2_waveform",
        title_en: "OP2 waveform",
        title_fr: "Forme d'onde OP2",
        short_title_en: "Wave",
        short_title_fr: "Onde",
        units: "",
        default_normalized: 0.0,
        step_count: 31,
        min_plain: 0.0,
        max_plain: 31.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_OPERATOR_WAVEFORM_LABELS),
    },
    ModuleParamDescriptor {
        id: 41,
        key: "op3_waveform",
        title_en: "OP3 waveform",
        title_fr: "Forme d'onde OP3",
        short_title_en: "Wave",
        short_title_fr: "Onde",
        units: "",
        default_normalized: 0.0,
        step_count: 31,
        min_plain: 0.0,
        max_plain: 31.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_OPERATOR_WAVEFORM_LABELS),
    },
    ModuleParamDescriptor {
        id: 42,
        key: "op4_waveform",
        title_en: "OP4 waveform",
        title_fr: "Forme d'onde OP4",
        short_title_en: "Wave",
        short_title_fr: "Onde",
        units: "",
        default_normalized: 0.0,
        step_count: 31,
        min_plain: 0.0,
        max_plain: 31.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_OPERATOR_WAVEFORM_LABELS),
    },
    ModuleParamDescriptor {
        id: 43,
        key: "amp_attack",
        title_en: "Amp attack",
        title_fr: "Attaque ampli",
        short_title_en: "A",
        short_title_fr: "A",
        units: "s",
        default_normalized: 0.174_742_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 44,
        key: "amp_decay",
        title_en: "Amp decay",
        title_fr: "Déclin ampli",
        short_title_en: "D",
        short_title_fr: "D",
        units: "s",
        default_normalized: 0.599_485,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 45,
        key: "amp_sustain",
        title_en: "Amp sustain",
        title_fr: "Maintien ampli",
        short_title_en: "S",
        short_title_fr: "S",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 46,
        key: "amp_release",
        title_en: "Amp release",
        title_fr: "Relâchement ampli",
        short_title_en: "R",
        short_title_fr: "R",
        units: "s",
        default_normalized: 0.575_257_5,
        step_count: 0,
        min_plain: 0.001,
        max_plain: 10.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 47,
        key: "amp_eg_mode",
        title_en: "Amp EG mode",
        title_fr: "Mode enveloppe ampli",
        short_title_en: "EG mode",
        short_title_fr: "Mode EG",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_EG_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 48,
        key: "op1_edges",
        title_en: "OP1 modulation targets",
        title_fr: "Cibles de modulation OP1",
        short_title_en: "Edges",
        short_title_fr: "Cibles",
        units: "",
        default_normalized: 0.0,
        step_count: 15,
        min_plain: 0.0,
        max_plain: 15.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 49,
        key: "op2_edges",
        title_en: "OP2 modulation targets",
        title_fr: "Cibles de modulation OP2",
        short_title_en: "Edges",
        short_title_fr: "Cibles",
        units: "",
        default_normalized: 1.0 / 15.0,
        step_count: 15,
        min_plain: 0.0,
        max_plain: 15.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 50,
        key: "op3_edges",
        title_en: "OP3 modulation targets",
        title_fr: "Cibles de modulation OP3",
        short_title_en: "Edges",
        short_title_fr: "Cibles",
        units: "",
        default_normalized: 2.0 / 15.0,
        step_count: 15,
        min_plain: 0.0,
        max_plain: 15.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 51,
        key: "op4_edges",
        title_en: "OP4 modulation targets",
        title_fr: "Cibles de modulation OP4",
        short_title_en: "Edges",
        short_title_fr: "Cibles",
        units: "",
        default_normalized: 4.0 / 15.0,
        step_count: 15,
        min_plain: 0.0,
        max_plain: 15.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 52,
        key: "op1_out",
        title_en: "OP1 to output",
        title_fr: "OP1 vers sortie",
        short_title_en: "Out",
        short_title_fr: "Sortie",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 53,
        key: "op2_out",
        title_en: "OP2 to output",
        title_fr: "OP2 vers sortie",
        short_title_en: "Out",
        short_title_fr: "Sortie",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 54,
        key: "op3_out",
        title_en: "OP3 to output",
        title_fr: "OP3 vers sortie",
        short_title_en: "Out",
        short_title_fr: "Sortie",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 55,
        key: "op4_out",
        title_en: "OP4 to output",
        title_fr: "OP4 vers sortie",
        short_title_en: "Out",
        short_title_fr: "Sortie",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 56,
        key: "op1_enabled",
        title_en: "OP1 enabled",
        title_fr: "OP1 actif",
        short_title_en: "On",
        short_title_fr: "Actif",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 57,
        key: "op2_enabled",
        title_en: "OP2 enabled",
        title_fr: "OP2 actif",
        short_title_en: "On",
        short_title_fr: "Actif",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 58,
        key: "op3_enabled",
        title_en: "OP3 enabled",
        title_fr: "OP3 actif",
        short_title_en: "On",
        short_title_fr: "Actif",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 59,
        key: "op4_enabled",
        title_en: "OP4 enabled",
        title_fr: "OP4 actif",
        short_title_en: "On",
        short_title_fr: "Actif",
        units: "",
        default_normalized: 1.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 60,
        key: "op1_source",
        title_en: "OP1 source",
        title_fr: "Source OP1",
        short_title_en: "A/W",
        short_title_fr: "A/W",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_OPERATOR_SOURCE_LABELS),
    },
    ModuleParamDescriptor {
        id: 61,
        key: "op2_source",
        title_en: "OP2 source",
        title_fr: "Source OP2",
        short_title_en: "A/W",
        short_title_fr: "A/W",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_OPERATOR_SOURCE_LABELS),
    },
    ModuleParamDescriptor {
        id: 62,
        key: "op3_source",
        title_en: "OP3 source",
        title_fr: "Source OP3",
        short_title_en: "A/W",
        short_title_fr: "A/W",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_OPERATOR_SOURCE_LABELS),
    },
    ModuleParamDescriptor {
        id: 63,
        key: "op4_source",
        title_en: "OP4 source",
        title_fr: "Source OP4",
        short_title_en: "A/W",
        short_title_fr: "A/W",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&FM_OPERATOR_SOURCE_LABELS),
    },
    ModuleParamDescriptor {
        id: 64,
        key: "op1_wt_pos",
        title_en: "OP1 WT Pos",
        title_fr: "WT Pos OP1",
        short_title_en: "WT Pos",
        short_title_fr: "WT Pos",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 65,
        key: "op2_wt_pos",
        title_en: "OP2 WT Pos",
        title_fr: "WT Pos OP2",
        short_title_en: "WT Pos",
        short_title_fr: "WT Pos",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 66,
        key: "op3_wt_pos",
        title_en: "OP3 WT Pos",
        title_fr: "WT Pos OP3",
        short_title_en: "WT Pos",
        short_title_fr: "WT Pos",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 67,
        key: "op4_wt_pos",
        title_en: "OP4 WT Pos",
        title_fr: "WT Pos OP4",
        short_title_en: "WT Pos",
        short_title_fr: "WT Pos",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
];

const SAMPLER_PLAY_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["One-shot", "Loop", "ADSR"],
    fr: &["One-shot", "Boucle", "ADSR"],
};

const SAMPLER_LOOP_DIRECTION_LABELS: EnumLabels = EnumLabels {
    en: &["Forward", "Reverse", "Ping-pong"],
    fr: &["Avant", "Inversé", "Ping-pong"],
};

const SAMPLER_VOICE_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["Polyphonic", "Monophonic"],
    fr: &["Polyphonique", "Monophonique"],
};

const SAMPLER_GLIDE_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["Glide Off", "Glide On"],
    fr: &["Glide Off", "Glide On"],
};

const SAMPLER_SAMPLE_MODE_LABELS: EnumLabels = EnumLabels {
    en: &["Single", "Round robin", "Random"],
    fr: &["Unique", "Round robin", "Aléatoire"],
};

const SAMPLER_SAMPLE_SLOT_LABELS: EnumLabels = EnumLabels {
    en: &[
        "Sample 1", "Sample 2", "Sample 3", "Sample 4", "Sample 5", "Sample 6", "Sample 7",
        "Sample 8",
    ],
    fr: &[
        "Échant. 1",
        "Échant. 2",
        "Échant. 3",
        "Échant. 4",
        "Échant. 5",
        "Échant. 6",
        "Échant. 7",
        "Échant. 8",
    ],
};

const SAMPLER_PARAMS: [ModuleParamDescriptor; 24] = [
    ModuleParamDescriptor {
        id: 1,
        key: "play_mode",
        title_en: "Play mode",
        title_fr: "Mode de lecture",
        short_title_en: "Play",
        short_title_fr: "Lecture",
        units: "",
        default_normalized: 0.0,
        step_count: 2,
        min_plain: 0.0,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&SAMPLER_PLAY_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 2,
        key: "loop_direction",
        title_en: "Loop direction",
        title_fr: "Sens de boucle",
        short_title_en: "Direction",
        short_title_fr: "Sens",
        units: "",
        default_normalized: 0.0,
        step_count: 2,
        min_plain: 0.0,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&SAMPLER_LOOP_DIRECTION_LABELS),
    },
    ModuleParamDescriptor {
        id: 3,
        key: "voice_mode",
        title_en: "Voice mode",
        title_fr: "Mode de voix",
        short_title_en: "Voices",
        short_title_fr: "Voix",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&SAMPLER_VOICE_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 4,
        key: "pitch",
        title_en: "Pitch",
        title_fr: "Hauteur",
        short_title_en: "Pitch",
        short_title_fr: "Hauteur",
        units: "st",
        default_normalized: 0.5,
        step_count: 48,
        min_plain: -24.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Semitones,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "finetune",
        title_en: "Finetune",
        title_fr: "Accordage fin",
        short_title_en: "Finetune",
        short_title_fr: "Fin",
        units: "ct",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -100.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Cents,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "varispeed",
        title_en: "Varispeed",
        title_fr: "Varispeed",
        short_title_en: "Varispeed",
        short_title_fr: "Varispeed",
        units: "x",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.25,
        max_plain: 4.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Multiplier,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "timestretch",
        title_en: "Timestretch",
        title_fr: "Timestretch",
        short_title_en: "Stretch",
        short_title_fr: "Stretch",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 8,
        key: "stretch",
        title_en: "Time stretch",
        title_fr: "Étirement temporel",
        short_title_en: "Time",
        short_title_fr: "Temps",
        units: "x",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.25,
        max_plain: 4.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Multiplier,
    },
    ModuleParamDescriptor {
        id: 9,
        key: "level",
        title_en: "Level",
        title_fr: "Niveau",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 0.8,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 10,
        key: "pan",
        title_en: "Pan",
        title_fr: "Panoramique",
        short_title_en: "Pan",
        short_title_fr: "Pan",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -1.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Balance,
    },
    ModuleParamDescriptor {
        id: 11,
        key: "root_note",
        title_en: "Root note",
        title_fr: "Note racine",
        short_title_en: "Root",
        short_title_fr: "Racine",
        units: "",
        default_normalized: 60.0 / 127.0,
        step_count: 127,
        min_plain: 0.0,
        max_plain: 127.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::MidiNote,
    },
    ModuleParamDescriptor {
        id: 12,
        key: "start",
        title_en: "Play start",
        title_fr: "Début de lecture",
        short_title_en: "Start",
        short_title_fr: "Début",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 13,
        key: "end",
        title_en: "Play end",
        title_fr: "Fin de lecture",
        short_title_en: "End",
        short_title_fr: "Fin",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 14,
        key: "loop_start",
        title_en: "Loop start",
        title_fr: "Début de boucle",
        short_title_en: "Loop A",
        short_title_fr: "Boucle A",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 15,
        key: "loop_end",
        title_en: "Loop end",
        title_fr: "Fin de boucle",
        short_title_en: "Loop B",
        short_title_fr: "Boucle B",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 16,
        key: "glide_mode",
        title_en: "Glide mode",
        title_fr: "Mode de glide",
        short_title_en: "Glide",
        short_title_fr: "Glide",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&SAMPLER_GLIDE_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 17,
        key: "glide_time",
        title_en: "Glide time",
        title_fr: "Temps de glide",
        short_title_en: "Glide",
        short_title_fr: "Glide",
        units: "s",
        default_normalized: 0.025,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 18,
        key: "sample_mode",
        title_en: "Sample playback",
        title_fr: "Lecture des échantillons",
        short_title_en: "Samples",
        short_title_fr: "Échant.",
        units: "",
        default_normalized: 0.0,
        step_count: 2,
        min_plain: 0.0,
        max_plain: 2.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&SAMPLER_SAMPLE_MODE_LABELS),
    },
    ModuleParamDescriptor {
        id: 19,
        key: "sample_slot",
        title_en: "Sample slot",
        title_fr: "Emplacement d'échantillon",
        short_title_en: "Slot",
        short_title_fr: "Slot",
        units: "",
        default_normalized: 0.0,
        step_count: 7,
        min_plain: 0.0,
        max_plain: 7.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&SAMPLER_SAMPLE_SLOT_LABELS),
    },
    ModuleParamDescriptor {
        id: 20,
        key: "crossfade",
        title_en: "Crossfade",
        title_fr: "Fondu enchaîné",
        short_title_en: "XFade",
        short_title_fr: "XFade",
        units: "ms",
        default_normalized: 0.005 / 0.2,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 0.2,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 21,
        key: "attack",
        title_en: "Attack",
        title_fr: "Attaque",
        short_title_en: "Attack",
        short_title_fr: "Attaque",
        units: "s",
        default_normalized: 0.005 / 5.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 5.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 22,
        key: "decay",
        title_en: "Decay",
        title_fr: "Décroissance",
        short_title_en: "Decay",
        short_title_fr: "Décroi.",
        units: "s",
        default_normalized: 0.1 / 5.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 5.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Seconds,
    },
    ModuleParamDescriptor {
        id: 23,
        key: "sustain",
        title_en: "Sustain",
        title_fr: "Maintien",
        short_title_en: "Sustain",
        short_title_fr: "Maintien",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Percent,
    },
    ModuleParamDescriptor {
        id: 24,
        key: "release",
        title_en: "Release",
        title_fr: "Relâchement",
        short_title_en: "Release",
        short_title_fr: "Relâch.",
        units: "s",
        default_normalized: 0.05 / 5.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 5.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Seconds,
    },
];

const GRANULAR_SYNC_LABELS: EnumLabels = EnumLabels {
    en: &["Free", "1/1", "1/2", "1/4", "1/8", "1/16", "1/32", "1/8T", "1/16T"],
    fr: &["Libre", "1/1", "1/2", "1/4", "1/8", "1/16", "1/32", "1/8T", "1/16T"],
};

const GRANULAR_PARAMS: [ModuleParamDescriptor; 23] = [
    ModuleParamDescriptor {
        id: 1,
        key: "grain_size",
        title_en: "Grain size",
        title_fr: "Taille de grain",
        short_title_en: "Grain size",
        short_title_fr: "Taille grain",
        units: "ms",
        default_normalized: 0.627_636_25,
        step_count: 0,
        min_plain: 5.0,
        max_plain: 500.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 2,
        key: "grain_rate",
        title_en: "Grain rate",
        title_fr: "Fréquence des grains",
        short_title_en: "Grain rate",
        short_title_fr: "Fréq. grains",
        units: "Hz",
        default_normalized: 0.939_909_65,
        step_count: 0,
        min_plain: 0.5,
        max_plain: 60.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 3,
        key: "position",
        title_en: "Position",
        title_fr: "Position",
        short_title_en: "Position",
        short_title_fr: "Position",
        units: "%",
        default_normalized: 0.3,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 4,
        key: "scan_speed",
        title_en: "Scan speed",
        title_fr: "Vitesse de balayage",
        short_title_en: "Scan speed",
        short_title_fr: "Vitesse scan",
        units: "x/s",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -4.0,
        max_plain: 4.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 5,
        key: "phase_align",
        title_en: "Phase align",
        title_fr: "Alignement de phase",
        short_title_en: "Phase align",
        short_title_fr: "Phase align",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 6,
        key: "pitch",
        title_en: "Pitch",
        title_fr: "Hauteur",
        short_title_en: "Pitch",
        short_title_fr: "Hauteur",
        units: "st",
        default_normalized: 0.5,
        step_count: 48,
        min_plain: -24.0,
        max_plain: 24.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 7,
        key: "reverse_chance",
        title_en: "Reverse Random",
        title_fr: "Inversion aléatoire",
        short_title_en: "Reverse Random",
        short_title_fr: "Reverse aléa.",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 8,
        key: "position_scatter",
        title_en: "Position Random",
        title_fr: "Position aléatoire",
        short_title_en: "Position Random",
        short_title_fr: "Position aléa.",
        units: "%",
        default_normalized: 0.15,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 9,
        key: "warm_start",
        title_en: "Warm start",
        title_fr: "Démarrage à chaud",
        short_title_en: "Warm start",
        short_title_fr: "Warm start",
        units: "",
        default_normalized: 0.0,
        step_count: 1,
        min_plain: 0.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::OnOff,
    },
    ModuleParamDescriptor {
        id: 10,
        key: "pitch_scatter",
        title_en: "Pitch random",
        title_fr: "Hauteur aléatoire",
        short_title_en: "Pitch random",
        short_title_fr: "Pitch aléa.",
        units: "st",
        default_normalized: 0.006_666_667,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 12.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 11,
        key: "stereo_scatter",
        title_en: "Stereo Random",
        title_fr: "Stéréo aléatoire",
        short_title_en: "Stereo Random",
        short_title_fr: "Stereo aléa.",
        units: "%",
        default_normalized: 0.65,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 12,
        key: "pan",
        title_en: "Pan",
        title_fr: "Panoramique",
        short_title_en: "Pan",
        short_title_fr: "Pan",
        units: "",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: -1.0,
        max_plain: 1.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 13,
        key: "level",
        title_en: "Level",
        title_fr: "Niveau",
        short_title_en: "Level",
        short_title_fr: "Niveau",
        units: "%",
        default_normalized: 0.85,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 14,
        key: "root_note",
        title_en: "Root note",
        title_fr: "Note racine",
        short_title_en: "Root note",
        short_title_fr: "Note racine",
        units: "",
        default_normalized: 0.377_952_76,
        step_count: 127,
        min_plain: 0.0,
        max_plain: 127.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::MidiNote,
    },
    ModuleParamDescriptor {
        id: 15,
        key: "loop_start",
        title_en: "Loop start",
        title_fr: "Début de boucle",
        short_title_en: "Loop start",
        short_title_fr: "Début boucle",
        units: "%",
        default_normalized: 0.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 16,
        key: "loop_end",
        title_en: "Loop end",
        title_fr: "Fin de boucle",
        short_title_en: "Loop end",
        short_title_fr: "Fin boucle",
        units: "%",
        default_normalized: 1.0,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 17,
        key: "grain_sync",
        title_en: "Grain sync",
        title_fr: "Synchronisation des grains",
        short_title_en: "Grain sync",
        short_title_fr: "Synchro grains",
        units: "",
        default_normalized: 0.5,
        step_count: 8,
        min_plain: 0.0,
        max_plain: 8.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Enum(&GRANULAR_SYNC_LABELS),
    },
    ModuleParamDescriptor {
        id: 18,
        key: "velocity",
        title_en: "Velocity",
        title_fr: "Vélocité",
        short_title_en: "Velocity",
        short_title_fr: "Vélocité",
        units: "%",
        default_normalized: 0.7,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 19,
        key: "width",
        title_en: "Width",
        title_fr: "Largeur",
        short_title_en: "Width",
        short_title_fr: "Largeur",
        units: "%",
        default_normalized: 0.5,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 200.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 20,
        key: "amp_attack",
        title_en: "Amp attack",
        title_fr: "Attaque amp.",
        short_title_en: "Amp attack",
        short_title_fr: "Attaque amp.",
        units: "ms",
        default_normalized: 0.317_951_01,
        step_count: 0,
        min_plain: 1.0,
        max_plain: 5000.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 21,
        key: "amp_decay",
        title_en: "Amp decay",
        title_fr: "Déclin amp.",
        short_title_en: "Amp decay",
        short_title_fr: "Déclin amp.",
        units: "ms",
        default_normalized: 0.729_654_5,
        step_count: 0,
        min_plain: 1.0,
        max_plain: 5000.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Integer,
    },
    ModuleParamDescriptor {
        id: 22,
        key: "amp_sustain",
        title_en: "Amp sustain",
        title_fr: "Maintien amp.",
        short_title_en: "Amp sustain",
        short_title_fr: "Maintien amp.",
        units: "%",
        default_normalized: 0.75,
        step_count: 0,
        min_plain: 0.0,
        max_plain: 100.0,
        scale: ModuleParamScale::Linear,
        format: ModuleParamFormat::Decimal,
    },
    ModuleParamDescriptor {
        id: 23,
        key: "amp_release",
        title_en: "Amp release",
        title_fr: "Relâch. amp.",
        short_title_en: "Amp release",
        short_title_fr: "Relâch. amp.",
        units: "ms",
        default_normalized: 0.760_458_5,
        step_count: 0,
        min_plain: 1.0,
        max_plain: 5000.0,
        scale: ModuleParamScale::Logarithmic,
        format: ModuleParamFormat::Integer,
    },
];

/// One MIDI splitter rule (applies to rule output `index`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitterRule {
    pub enabled: bool,
    pub key_min: u8,
    pub key_max: u8,
    pub velocity_min: u8,
    pub velocity_max: u8,
    pub channel_mask: u16,
    pub notes: bool,
    pub cc: bool,
    pub pitch_bend: bool,
}

impl Default for SplitterRule {
    fn default() -> Self {
        Self {
            enabled: true,
            key_min: 0,
            key_max: 127,
            velocity_min: 0,
            velocity_max: 127,
            channel_mask: u16::MAX,
            notes: true,
            cc: true,
            pitch_bend: true,
        }
    }
}

impl SplitterRule {
    /// Sanitizes ranges and channel mask.
    pub fn sanitized(self) -> Self {
        let key_min = self.key_min.min(127);
        let key_max = self.key_max.min(127);
        let velocity_min = self.velocity_min.min(127);
        let velocity_max = self.velocity_max.min(127);
        Self {
            enabled: self.enabled,
            key_min: key_min.min(key_max),
            key_max: key_min.max(key_max),
            velocity_min: velocity_min.min(velocity_max),
            velocity_max: velocity_min.max(velocity_max),
            channel_mask: self.channel_mask,
            notes: self.notes,
            cc: self.cc,
            pitch_bend: self.pitch_bend,
        }
    }

    /// Whether `event` (not a note-on/note-off, which use the dedicated routing table) matches.
    fn matches(&self, event: &MidiEvent) -> bool {
        if !self.enabled {
            return false;
        }
        let channel = event.channel().min(15);
        if self.channel_mask & (1u16 << channel) == 0 {
            return false;
        }
        match *event {
            MidiEvent::NoteOn { key, velocity, .. } => {
                if !self.notes {
                    return false;
                }
                let velocity = if velocity.is_finite() {
                    (velocity.clamp(0.0, 1.0) * 127.0).round() as u8
                } else {
                    0
                };
                key >= self.key_min
                    && key <= self.key_max
                    && velocity >= self.velocity_min
                    && velocity <= self.velocity_max
            }
            MidiEvent::NoteOff { .. } => self.notes,
            MidiEvent::PolyPressure { key, .. } => {
                self.notes && key >= self.key_min && key <= self.key_max
            }
            MidiEvent::ControlChange { .. }
            | MidiEvent::ChannelPressure { .. }
            | MidiEvent::ProgramChange { .. } => self.cc,
            MidiEvent::PitchBend { .. } => self.pitch_bend,
        }
    }
}

/// Default 16-step pattern of the step sequencer (the remaining steps repeat the pattern).
const STEP_SEQUENCER_DEFAULT_PATTERN: [f32; 16] = [
    0.2, 0.4, 0.6, 0.8, 1.0, 0.8, 0.6, 0.4, 0.1, 0.35, 0.65, 0.9, 0.75, 0.5, 0.3, 0.15,
];

/// Default value of one sequencer step (`0..=1`).
pub fn step_sequencer_default_step(index: usize) -> f32 {
    STEP_SEQUENCER_DEFAULT_PATTERN[index % STEP_SEQUENCER_DEFAULT_PATTERN.len()]
}

/// Complete saved/runtime state of a built-in module (normalized parameters + module-specific
/// configuration). Used for persistence, undo and module UI edits.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleState {
    pub kind: ModuleKind,
    /// Normalized parameter values in descriptor order (`id - 1`).
    pub params: Vec<f32>,
    /// MIDI channel selector filter mask (bit `n` = internal channel `n`, i.e. user channel n+1).
    pub channel_mask: u16,
    /// MIDI splitter rules for the 4 rule outputs.
    pub splitter_rules: [SplitterRule; MODULE_SPLITTER_RULE_COUNT],
    /// MIDI splitter rest output enabled.
    pub splitter_rest_enabled: bool,
    /// User-visible names of the 4 MIDI splitter outputs (empty = default label).
    pub splitter_names: [String; MODULE_SPLITTER_RULE_COUNT],
    /// Programmable step values of the step sequencer (`0..=1`).
    pub sequencer_steps: [f32; MODULE_SEQUENCER_MAX_STEPS],
    /// Wavetable key of the wavetable generator (relative built-in path or absolute user path).
    pub wavetable: String,
    /// Per-operator wavetable keys of the FM Synth module (relative built-in path or absolute
    /// user path). Empty for every other module kind.
    pub fm_wavetables: [String; FM_OPERATOR_COUNT],
    /// Wavetable module theme color (RGB from the macro palette); `None` = default accent.
    pub theme_color: Option<[u8; 3]>,
    /// Sample file path of the Sampler / Granular modules (absolute path, empty = no sample).
    /// For the Sampler this mirrors the first slot of [`Self::samples`].
    pub sample: String,
    /// Sample file paths of the 8 Sampler slots (Granular only uses slot 1).
    pub samples: [String; SAMPLER_SAMPLE_SLOTS],
}

impl ModuleState {
    /// Default state for `kind`.
    pub fn default_for(kind: ModuleKind) -> Self {
        let params = kind
            .parameters()
            .iter()
            .map(|descriptor| sanitize_normalized(descriptor.default_normalized))
            .collect();
        let mut rules = [SplitterRule::default(); MODULE_SPLITTER_RULE_COUNT];
        if kind == ModuleKind::MidiSplitter {
            rules[0].key_min = 0;
            rules[0].key_max = 59;
            rules[1].key_min = 60;
            rules[1].key_max = 127;
            rules[2].enabled = false;
            rules[3].enabled = false;
        }
        let splitter_names = if kind == ModuleKind::MidiSplitter {
            std::array::from_fn(|_| "Output".to_string())
        } else {
            std::array::from_fn(|_| String::new())
        };
        let sequencer_steps = std::array::from_fn(|index| {
            if kind == ModuleKind::StepSequencer {
                step_sequencer_default_step(index)
            } else {
                0.0
            }
        });
        let wavetable = if kind == ModuleKind::Wavetable {
            wavetable::DEFAULT_WAVETABLE_KEY.to_string()
        } else {
            String::new()
        };
        let fm_wavetables = if kind == ModuleKind::FmSynth {
            std::array::from_fn(|_| wavetable::DEFAULT_WAVETABLE_KEY.to_string())
        } else {
            std::array::from_fn(|_| String::new())
        };
        Self {
            kind,
            params,
            channel_mask: u16::MAX,
            splitter_rules: rules,
            splitter_rest_enabled: false,
            splitter_names,
            sequencer_steps,
            wavetable,
            fm_wavetables,
            theme_color: None,
            sample: String::new(),
            samples: std::array::from_fn(|_| String::new()),
        }
    }

    /// Replacement `kind`/state mismatch or invalid values are sanitized.
    pub fn sanitized(mut self) -> Self {
        let descriptors = self.kind.parameters();
        let mut params = Vec::with_capacity(descriptors.len());
        for (index, descriptor) in descriptors.iter().enumerate() {
            let default = sanitize_normalized(descriptor.default_normalized);
            let value = match self.params.get(index).copied() {
                Some(value) if value.is_finite() => sanitize_normalized(value),
                _ => default,
            };
            params.push(value);
        }
        self.params = params;
        for rule in &mut self.splitter_rules {
            *rule = rule.sanitized();
        }
        for step in &mut self.sequencer_steps {
            *step = sanitize_normalized(*step);
        }
        if self.kind == ModuleKind::MidiSplitter {
            // The exposed "Rest output enabled" parameter is the single source of truth; the
            // boolean mirrors it for the UI and older saved payloads.
            self.splitter_rest_enabled = self.params.first().copied().unwrap_or(0.0) >= 0.5;
            for name in &mut self.splitter_names {
                *name = name.trim().chars().take(24).collect();
            }
        } else {
            for name in &mut self.splitter_names {
                name.clear();
            }
        }
        if self.kind == ModuleKind::Wavetable && self.wavetable.trim().is_empty() {
            self.wavetable = wavetable::DEFAULT_WAVETABLE_KEY.to_string();
        } else if self.kind != ModuleKind::Wavetable {
            self.wavetable.clear();
        }
        if self.kind == ModuleKind::FmSynth {
            for entry in &mut self.fm_wavetables {
                if entry.trim().is_empty() {
                    *entry = wavetable::DEFAULT_WAVETABLE_KEY.to_string();
                }
            }
        } else {
            for entry in &mut self.fm_wavetables {
                entry.clear();
            }
        }
        if !matches!(
            self.kind,
            ModuleKind::Wavetable | ModuleKind::Oscillator | ModuleKind::FmSynth
        ) {
            self.theme_color = None;
        }
        if matches!(self.kind, ModuleKind::Sampler | ModuleKind::Granular) {
            // `sample` is the legacy single-sample field (slot 1). Keep it and `samples[0]` in
            // sync, accepting either one when restoring older patches or tests.
            if !self.sample.trim().is_empty() && self.sample != self.samples[0] {
                self.samples[0] = self.sample.clone();
            } else if self.samples[0] != self.sample {
                self.sample = self.samples[0].clone();
            }
            if self.kind == ModuleKind::Granular {
                for slot in self.samples.iter_mut().skip(1) {
                    slot.clear();
                }
            }
        } else {
            self.sample.clear();
            for slot in &mut self.samples {
                slot.clear();
            }
        }
        self
    }

    /// Normalized value of sequencer step `index` (default pattern when out of range).
    pub fn sequencer_step(&self, index: usize) -> f32 {
        self.sequencer_steps
            .get(index)
            .copied()
            .map(sanitize_normalized)
            .unwrap_or(0.0)
    }

    /// Updates sequencer step `index` if it exists.
    pub fn set_sequencer_step(&mut self, index: usize, normalized: f32) -> bool {
        let Some(slot) = self.sequencer_steps.get_mut(index) else {
            return false;
        };
        *slot = sanitize_normalized(normalized);
        true
    }

    /// Normalized value of parameter `id`.
    pub fn parameter(&self, id: ParamId) -> f32 {
        self.params
            .get(id.saturating_sub(1) as usize)
            .copied()
            .map(sanitize_normalized)
            .unwrap_or(0.0)
    }

    /// Updates parameter `id` if it exists.
    pub fn set_parameter(&mut self, id: ParamId, normalized: f32) -> bool {
        let Some(slot) = self.params.get_mut(id.saturating_sub(1) as usize) else {
            return false;
        };
        *slot = sanitize_normalized(normalized);
        true
    }
}

struct SplitterRuleAtomics {
    enabled: AtomicBool,
    key_min: AtomicU32,
    key_max: AtomicU32,
    velocity_min: AtomicU32,
    velocity_max: AtomicU32,
    channel_mask: AtomicU32,
    notes: AtomicBool,
    cc: AtomicBool,
    pitch_bend: AtomicBool,
}

impl SplitterRuleAtomics {
    fn new(rule: SplitterRule) -> Self {
        let rule = rule.sanitized();
        Self {
            enabled: AtomicBool::new(rule.enabled),
            key_min: AtomicU32::new(u32::from(rule.key_min)),
            key_max: AtomicU32::new(u32::from(rule.key_max)),
            velocity_min: AtomicU32::new(u32::from(rule.velocity_min)),
            velocity_max: AtomicU32::new(u32::from(rule.velocity_max)),
            channel_mask: AtomicU32::new(u32::from(rule.channel_mask)),
            notes: AtomicBool::new(rule.notes),
            cc: AtomicBool::new(rule.cc),
            pitch_bend: AtomicBool::new(rule.pitch_bend),
        }
    }

    fn get(&self) -> SplitterRule {
        SplitterRule {
            enabled: self.enabled.load(Ordering::Acquire),
            key_min: self.key_min.load(Ordering::Acquire).min(127) as u8,
            key_max: self.key_max.load(Ordering::Acquire).min(127) as u8,
            velocity_min: self.velocity_min.load(Ordering::Acquire).min(127) as u8,
            velocity_max: self.velocity_max.load(Ordering::Acquire).min(127) as u8,
            channel_mask: self.channel_mask.load(Ordering::Acquire) as u16,
            notes: self.notes.load(Ordering::Acquire),
            cc: self.cc.load(Ordering::Acquire),
            pitch_bend: self.pitch_bend.load(Ordering::Acquire),
        }
        .sanitized()
    }

    fn set(&self, rule: SplitterRule) {
        let rule = rule.sanitized();
        self.enabled.store(rule.enabled, Ordering::Release);
        self.key_min.store(u32::from(rule.key_min), Ordering::Release);
        self.key_max.store(u32::from(rule.key_max), Ordering::Release);
        self.velocity_min
            .store(u32::from(rule.velocity_min), Ordering::Release);
        self.velocity_max
            .store(u32::from(rule.velocity_max), Ordering::Release);
        self.channel_mask
            .store(u32::from(rule.channel_mask), Ordering::Release);
        self.notes.store(rule.notes, Ordering::Release);
        self.cc.store(rule.cc, Ordering::Release);
        self.pitch_bend.store(rule.pitch_bend, Ordering::Release);
    }
}

/// One generation of loaded FM Synth operator wavetables. The loader publishes a raw pointer
/// to it; active/retired `Arc`s in `FmWavetableStore` keep it alive until the audio thread has
/// moved to a newer generation.
struct FmWavetableBank {
    tables: [Arc<Wavetable>; FM_OPERATOR_COUNT],
    generation: u64,
}

/// Loader-thread ownership of the FM wavetable banks and of the keys matching the active bank.
struct FmWavetableStore {
    active: Option<Arc<FmWavetableBank>>,
    retired: Vec<Arc<FmWavetableBank>>,
    loaded_keys: Option<[String; FM_OPERATOR_COUNT]>,
    next_generation: u64,
}

impl FmWavetableStore {
    fn new() -> Self {
        Self {
            active: None,
            retired: Vec::new(),
            loaded_keys: None,
            next_generation: 1,
        }
    }
}

/// Loads the four per-operator wavetables for `keys` (loader thread only), reusing a single
/// loaded table when several operators select the same key.
fn load_fm_operator_wavetables(
    keys: &[String; FM_OPERATOR_COUNT],
) -> [Arc<Wavetable>; FM_OPERATOR_COUNT] {
    let mut loaded: Vec<(String, Arc<Wavetable>)> = Vec::with_capacity(FM_OPERATOR_COUNT);
    std::array::from_fn(|index| {
        let key = &keys[index];
        if let Some((_, table)) = loaded.iter().find(|(loaded_key, _)| loaded_key == key) {
            return Arc::clone(table);
        }
        let table = Arc::new(
            wavetable::resolve_wavetable_path(key)
                .and_then(|path| wavetable::load_wavetable(&path).ok())
                .unwrap_or_else(Wavetable::fallback_sine),
        );
        loaded.push((key.clone(), Arc::clone(&table)));
        table
    })
}

/// Lock-free shared control block of one built-in module. The UI/loader thread writes base
/// parameter values and module state; the audio thread reads them (and writes back the modulator
/// output value/phase) using atomics only, so edits apply live without rebuilding the graph.
pub struct ModuleControl {
    kind: ModuleKind,
    parameters: Vec<AtomicU32>,
    modulation: Arc<AtomicU32>,
    phase: AtomicU32,
    channel_mask: AtomicU32,
    splitter_rules: [SplitterRuleAtomics; MODULE_SPLITTER_RULE_COUNT],
    splitter_rest_enabled: AtomicBool,
    /// User-visible output names of the MIDI splitter (UI/loader threads only).
    splitter_names: Mutex<[String; MODULE_SPLITTER_RULE_COUNT]>,
    /// Last MIDI note seen on the splitter input (u32::MAX = none) and its velocity 0..=127.
    splitter_input_note: AtomicU32,
    splitter_input_velocity: AtomicU32,
    /// Last MIDI channel received by the channel selector (u32::MAX = none).
    midi_input_channel: AtomicU32,
    sequencer_steps: [AtomicU32; MODULE_SEQUENCER_MAX_STEPS],
    /// Selected wavetable key for wavetable generator modules (loader/UI threads only).
    wavetable: Mutex<String>,
    /// Per-operator wavetable keys of the FM Synth module (loader/UI threads only).
    fm_wavetables: Mutex<[String; FM_OPERATOR_COUNT]>,
    /// Wavetable module theme color encoded as `THEME_COLOR_FLAG | 0xRRGGBB` (0 = default).
    theme_color: AtomicU32,
    /// Loaded wavetable shared with the UI 3D preview (module/loader/UI threads only).
    wavetable_preview: Mutex<Option<Arc<Wavetable>>>,
    /// Loaded FM Synth operator wavetables shared with the UI frame preview (loader/UI only).
    fm_wavetable_preview: Mutex<[Option<Arc<Wavetable>>; FM_OPERATOR_COUNT]>,
    /// Published FM operator wavetable bank read lock-free by the audio thread.
    fm_wavetable_bank: AtomicPtr<FmWavetableBank>,
    /// Generation of the last bank loaded by the audio thread (0 before the first block).
    fm_wavetable_in_use: AtomicU64,
    /// True while superseded FM wavetable banks await reclamation by the loader thread.
    fm_wavetable_retired: AtomicBool,
    /// Loader-thread ownership of active/retired FM wavetable banks and cache keys.
    fm_wavetable_store: Mutex<FmWavetableStore>,
    /// Sample file paths for the 8 Sampler slots / Granular slot 1 (loader/UI threads only).
    sample_path: Mutex<[String; SAMPLER_SAMPLE_SLOTS]>,
    /// Loaded samples shared with the UI waveform preview (loader/UI threads only).
    sample_preview: Mutex<Option<[Arc<SampleBuffer>; SAMPLER_SAMPLE_SLOTS]>>,
    /// Lock-free recording buffer registered by the processor (loader/UI threads only).
    recorder: Mutex<Option<Arc<RecorderBuffer>>>,
    /// True while the module records its audio input (UI sets it, audio thread reads it).
    recording: AtomicBool,
    /// Oscillator frequency in Hz reported by the audio thread for smooth UI phase animation.
    display_rate: AtomicU32,
}

/// Bit set in the encoded [`ModuleControl::theme_color`] value when a custom color is selected.
const THEME_COLOR_FLAG: u32 = 1 << 24;

fn encode_theme_color(color: Option<[u8; 3]>) -> u32 {
    match color {
        Some([r, g, b]) => {
            THEME_COLOR_FLAG | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
        }
        None => 0,
    }
}

fn decode_theme_color(bits: u32) -> Option<[u8; 3]> {
    if bits & THEME_COLOR_FLAG == 0 {
        return None;
    }
    Some([
        ((bits >> 16) & 0xFF) as u8,
        ((bits >> 8) & 0xFF) as u8,
        (bits & 0xFF) as u8,
    ])
}

impl std::fmt::Debug for ModuleControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModuleControl")
            .field("kind", &self.kind)
            .field("state", &self.state())
            .finish()
    }
}

impl ModuleControl {
    /// Creates a control block initialized from `state` (its kind is authoritative).
    pub fn new(state: &ModuleState) -> Self {
        let state = state.clone().sanitized();
        let parameters = state
            .params
            .iter()
            .map(|value| AtomicU32::new(value.to_bits()))
            .collect();
        let splitter_rules = std::array::from_fn(|index| {
            SplitterRuleAtomics::new(
                state
                    .splitter_rules
                    .get(index)
                    .copied()
                    .unwrap_or_default(),
            )
        });
        let sequencer_steps = std::array::from_fn(|index| {
            AtomicU32::new(sanitize_normalized(state.sequencer_steps[index]).to_bits())
        });
        Self {
            kind: state.kind,
            parameters,
            modulation: Arc::new(AtomicU32::new(0.5f32.to_bits())),
            phase: AtomicU32::new(0.0f32.to_bits()),
            channel_mask: AtomicU32::new(u32::from(state.channel_mask)),
            splitter_rules,
            splitter_rest_enabled: AtomicBool::new(state.splitter_rest_enabled),
            splitter_names: Mutex::new(state.splitter_names.clone()),
            splitter_input_note: AtomicU32::new(u32::MAX),
            splitter_input_velocity: AtomicU32::new(0),
            midi_input_channel: AtomicU32::new(u32::MAX),
            sequencer_steps,
            wavetable: Mutex::new(state.wavetable.clone()),
            fm_wavetables: Mutex::new(state.fm_wavetables.clone()),
            theme_color: AtomicU32::new(encode_theme_color(state.theme_color)),
            wavetable_preview: Mutex::new(None),
            fm_wavetable_preview: Mutex::new(std::array::from_fn(|_| None)),
            fm_wavetable_bank: AtomicPtr::new(std::ptr::null_mut()),
            fm_wavetable_in_use: AtomicU64::new(0),
            fm_wavetable_retired: AtomicBool::new(false),
            fm_wavetable_store: Mutex::new(FmWavetableStore::new()),
            sample_path: Mutex::new(state.samples.clone()),
            sample_preview: Mutex::new(None),
            recorder: Mutex::new(None),
            recording: AtomicBool::new(false),
            display_rate: AtomicU32::new(0.0f32.to_bits()),
        }
    }

    pub fn kind(&self) -> ModuleKind {
        self.kind
    }

    pub fn parameter_count(&self) -> usize {
        self.parameters.len()
    }

    /// Current normalized base value of parameter `id`.
    pub fn parameter(&self, id: ParamId) -> f32 {
        let Some(index) = id.checked_sub(1).map(|value| value as usize) else {
            return 0.0;
        };
        self.parameters
            .get(index)
            .map(|slot| sanitize_normalized(f32::from_bits(slot.load(Ordering::Acquire))))
            .unwrap_or(0.0)
    }

    /// Sets normalized base value of parameter `id`; returns `false` when `id` is unknown.
    pub fn set_parameter(&self, id: ParamId, normalized: f32) -> bool {
        let Some(index) = id.checked_sub(1).map(|value| value as usize) else {
            return false;
        };
        let Some(slot) = self.parameters.get(index) else {
            return false;
        };
        slot.store(sanitize_normalized(normalized).to_bits(), Ordering::Release);
        true
    }

    /// Copies all normalized parameters to `out` (audio thread; no allocation).
    pub fn write_parameters(&self, out: &mut [f32]) -> usize {
        let mut written = 0;
        for (slot, destination) in self.parameters.iter().zip(out.iter_mut()) {
            *destination = sanitize_normalized(f32::from_bits(slot.load(Ordering::Acquire)));
            written += 1;
        }
        written
    }

    /// Shared atomic holding the current normalized modulation output of an LFO/envelope.
    pub fn modulation_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.modulation)
    }

    /// Current modulation output (`0..=1`).
    pub fn modulation(&self) -> f32 {
        sanitize_normalized(f32::from_bits(self.modulation.load(Ordering::Acquire)))
    }

    /// Audio thread: stores the modulation output for the current block.
    pub fn set_modulation(&self, value: f32) {
        self.modulation
            .store(sanitize_normalized(value).to_bits(), Ordering::Release);
    }

    /// Current display phase (`0..=1`) or envelope level of a modulator.
    pub fn phase(&self) -> f32 {
        let value = f32::from_bits(self.phase.load(Ordering::Acquire));
        if value.is_finite() {
            value
        } else {
            0.0
        }
    }

    /// Audio thread: stores the display phase/level.
    pub fn set_phase(&self, value: f32) {
        let value = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.phase.store(value.to_bits(), Ordering::Release);
    }

    /// Oscillator frequency in Hz reported by the audio thread (0 when unknown), used by the UI
    /// to extrapolate the displayed phase smoothly between audio blocks.
    pub fn display_rate(&self) -> f32 {
        let value = f32::from_bits(self.display_rate.load(Ordering::Acquire));
        if value.is_finite() && value > 0.0 {
            value
        } else {
            0.0
        }
    }

    /// Audio thread: reports the current oscillator frequency in Hz for the UI animation.
    pub fn set_display_rate(&self, hertz: f32) {
        let value = if hertz.is_finite() && hertz > 0.0 {
            hertz
        } else {
            0.0
        };
        self.display_rate.store(value.to_bits(), Ordering::Release);
    }

    pub fn channel_mask(&self) -> u16 {
        self.channel_mask.load(Ordering::Acquire) as u16
    }

    pub fn set_channel_mask(&self, mask: u16) {
        self.channel_mask.store(u32::from(mask), Ordering::Release);
    }

    pub fn splitter_rule(&self, index: usize) -> SplitterRule {
        self.splitter_rules
            .get(index)
            .map(SplitterRuleAtomics::get)
            .unwrap_or_default()
    }

    pub fn set_splitter_rule(&self, index: usize, rule: SplitterRule) {
        if let Some(slot) = self.splitter_rules.get(index) {
            slot.set(rule);
        }
    }

    /// User-visible names of the 4 MIDI splitter outputs (UI/loader threads only).
    pub fn splitter_names(&self) -> [String; MODULE_SPLITTER_RULE_COUNT] {
        self.splitter_names
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Last MIDI note and velocity (0..=127) received by the splitter, if any.
    pub fn splitter_input_monitor(&self) -> Option<(u8, u8)> {
        let note = self.splitter_input_note.load(Ordering::Acquire);
        if note == u32::MAX {
            None
        } else {
            Some((
                note.min(127) as u8,
                self.splitter_input_velocity.load(Ordering::Acquire).min(127) as u8,
            ))
        }
    }

    /// Audio thread: records the last note/velocity seen on the splitter input.
    pub fn set_splitter_input_monitor(&self, note: u8, velocity: u8) {
        self.splitter_input_note
            .store(u32::from(note.min(127)), Ordering::Release);
        self.splitter_input_velocity
            .store(u32::from(velocity.min(127)), Ordering::Release);
    }

    /// Last MIDI channel (0..=15) received by the channel selector, if any.
    pub fn midi_input_channel(&self) -> Option<u8> {
        let channel = self.midi_input_channel.load(Ordering::Acquire);
        if channel == u32::MAX {
            None
        } else {
            Some(channel.min(15) as u8)
        }
    }

    /// Audio thread: records the last received MIDI channel of the channel selector.
    pub fn set_midi_input_channel(&self, channel: u8) {
        self.midi_input_channel
            .store(u32::from(channel.min(15)), Ordering::Release);
    }

    pub fn splitter_rest_enabled(&self) -> bool {
        if self.kind == ModuleKind::MidiSplitter {
            self.parameter(1) >= 0.5
        } else {
            self.splitter_rest_enabled.load(Ordering::Acquire)
        }
    }

    pub fn set_splitter_rest_enabled(&self, enabled: bool) {
        self.set_parameter(1, if enabled { 1.0 } else { 0.0 });
        self.splitter_rest_enabled.store(enabled, Ordering::Release);
    }

    /// Current normalized value of sequencer step `index` (`0..=63`).
    pub fn sequencer_step(&self, index: usize) -> f32 {
        self.sequencer_steps
            .get(index)
            .map(|slot| sanitize_normalized(f32::from_bits(slot.load(Ordering::Acquire))))
            .unwrap_or(0.0)
    }

    /// Updates sequencer step `index` live; returns `false` when out of range.
    pub fn set_sequencer_step(&self, index: usize, normalized: f32) -> bool {
        let Some(slot) = self.sequencer_steps.get(index) else {
            return false;
        };
        slot.store(sanitize_normalized(normalized).to_bits(), Ordering::Release);
        true
    }

    /// Selected wavetable key of a wavetable generator module (UI/loader thread only).
    pub fn wavetable_path(&self) -> String {
        self.wavetable
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Selected wavetable keys of the FM Synth operators (UI/loader thread only).
    pub fn fm_wavetable_paths(&self) -> [String; FM_OPERATOR_COUNT] {
        self.fm_wavetables
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Loaded wavetable shared for the UI 3D preview, if the processor has loaded one.
    pub fn loaded_wavetable(&self) -> Option<Arc<Wavetable>> {
        self.wavetable_preview
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Stores the loaded wavetable for the UI preview (loader thread only).
    pub fn set_loaded_wavetable(&self, table: Arc<Wavetable>) {
        let mut guard = self
            .wavetable_preview
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(table);
    }

    /// Loaded wavetable of FM Synth operator `operator` for the UI frame preview.
    pub fn loaded_fm_wavetable(&self, operator: usize) -> Option<Arc<Wavetable>> {
        self.fm_wavetable_preview
            .lock()
            .ok()
            .and_then(|guard| guard.get(operator).cloned().flatten())
    }

    /// Loader thread only: loads the per-operator wavetables for the current keys, publishes
    /// them atomically for the audio thread and updates the UI preview. No-op when the active
    /// bank already matches the keys.
    pub fn ensure_fm_wavetables_loaded(&self) {
        let keys = self.fm_wavetable_paths();
        {
            let store = self
                .fm_wavetable_store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if store.active.is_some() && store.loaded_keys.as_ref() == Some(&keys) {
                return;
            }
        }
        let tables = load_fm_operator_wavetables(&keys);
        let mut store = self
            .fm_wavetable_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if store.active.is_some() && store.loaded_keys.as_ref() == Some(&keys) {
            return;
        }
        let generation = store.next_generation.max(1);
        store.next_generation = generation.wrapping_add(1).max(1);
        let bank = Arc::new(FmWavetableBank { tables, generation });
        let pointer = Arc::as_ptr(&bank) as *mut FmWavetableBank;
        if let Some(previous) = store.active.replace(Arc::clone(&bank)) {
            store.retired.push(previous);
            self.fm_wavetable_retired.store(true, Ordering::Release);
        }
        store.loaded_keys = Some(keys);
        self.fm_wavetable_bank.store(pointer, Ordering::Release);
        drop(store);
        if let Ok(mut preview) = self.fm_wavetable_preview.lock() {
            *preview = std::array::from_fn(|index| Some(Arc::clone(&bank.tables[index])));
        }
    }

    /// Loader thread only: drops superseded FM wavetable banks once the audio thread can no
    /// longer reference them. `audio_idle` is true when no audio block can be running.
    pub fn reclaim_fm_wavetables(&self, audio_idle: bool) {
        if !self.fm_wavetable_retired.load(Ordering::Acquire) {
            return;
        }
        let mut store = self
            .fm_wavetable_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if audio_idle {
            store.retired.clear();
        } else {
            let in_use = self.fm_wavetable_in_use.load(Ordering::Acquire);
            store.retired.retain(|bank| bank.generation >= in_use);
        }
        if store.retired.is_empty() {
            self.fm_wavetable_retired.store(false, Ordering::Release);
        }
    }

    /// All configured sample file paths (slot 1..8) of a Sampler / Granular module.
    pub fn sample_paths(&self) -> [String; SAMPLER_SAMPLE_SLOTS] {
        self.sample_path
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// First sample slot path (legacy single-sample accessor).
    pub fn sample_path(&self) -> String {
        self.sample_paths()[0].clone()
    }

    /// Current path of sample slot `slot` (`0..SAMPLER_SAMPLE_SLOTS`).
    pub fn sample_path_for_slot(&self, slot: usize) -> String {
        self.sample_paths()
            .get(slot.min(SAMPLER_SAMPLE_SLOTS - 1))
            .cloned()
            .unwrap_or_default()
    }

    /// Selected sample slot (`0..SAMPLER_SAMPLE_SLOTS`) of a Sampler module, 0 for Granular.
    pub fn selected_sample_slot(&self) -> usize {
        if self.kind != ModuleKind::Sampler {
            return 0;
        }
        (self.parameter(19) * (SAMPLER_SAMPLE_SLOTS - 1) as f32)
            .round()
            .clamp(0.0, (SAMPLER_SAMPLE_SLOTS - 1) as f32) as usize
    }

    /// Loaded sample of slot `slot` shared for the UI waveform preview.
    pub fn loaded_sample_for_slot(&self, slot: usize) -> Option<Arc<SampleBuffer>> {
        self.sample_preview
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .and_then(|samples| samples.get(slot.min(SAMPLER_SAMPLE_SLOTS - 1)).cloned())
            })
    }

    /// Loaded sample of the currently selected slot, if the processor loaded one.
    pub fn loaded_sample(&self) -> Option<Arc<SampleBuffer>> {
        self.loaded_sample_for_slot(self.selected_sample_slot())
    }

    /// Stores all loaded sample slots for the UI preview (loader thread only).
    pub fn set_loaded_samples(&self, samples: [Arc<SampleBuffer>; SAMPLER_SAMPLE_SLOTS]) {
        let mut guard = self
            .sample_preview
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(samples);
    }

    /// Stores a single loaded sample for the UI preview (slot 1; Granular/legacy path).
    pub fn set_loaded_sample(&self, sample: Arc<SampleBuffer>) {
        let mut guard = self
            .sample_preview
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_mut() {
            Some(samples) => samples[0] = sample,
            None => {
                let first = sample;
                *guard = Some(std::array::from_fn(|index| {
                    if index == 0 {
                        Arc::clone(&first)
                    } else {
                        Arc::new(SampleBuffer::empty(""))
                    }
                }));
            }
        }
    }

    /// Registers the lock-free recording buffer of the processor (loader thread only).
    pub fn set_recorder(&self, recorder: Arc<RecorderBuffer>) {
        let mut guard = self
            .recorder
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(recorder);
        self.recording.store(false, Ordering::Release);
    }

    /// Recording buffer of the processor, if it has been configured.
    pub fn recorder(&self) -> Option<Arc<RecorderBuffer>> {
        self.recorder
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Whether the module is currently recording its audio input (audio-thread safe).
    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::Acquire)
    }

    /// Starts recording into the registered recorder (UI thread).
    pub fn start_recording(&self) -> bool {
        let Some(recorder) = self.recorder() else {
            return false;
        };
        self.recording.store(false, Ordering::Release);
        recorder.reset();
        self.recording.store(true, Ordering::Release);
        true
    }

    /// Enables/disables recording without touching the recorder contents (UI thread).
    pub fn set_recording(&self, enabled: bool) {
        self.recording.store(enabled, Ordering::Release);
    }

    /// Copies the recorded frames without stopping recording (UI/background thread).
    pub fn recorded_snapshot(&self, name: &str) -> Option<SampleBuffer> {
        let recorder = self.recorder()?;
        Some(recorder.snapshot(name))
    }

    /// Stops recording and returns the recorded frames (UI thread).
    pub fn stop_recording(&self, name: &str) -> Option<SampleBuffer> {
        self.recording.store(false, Ordering::Release);
        self.recorded_snapshot(name)
    }

    /// Audio-thread helper: whether the audio thread should write into its recorder.
    pub fn recording_enabled(&self) -> bool {
        self.recording.load(Ordering::Acquire)
    }

    /// Snapshot of the complete module state (UI/loader thread; allocates the parameter vector).
    pub fn state(&self) -> ModuleState {
        let params: Vec<f32> = self
            .parameters
            .iter()
            .map(|slot| sanitize_normalized(f32::from_bits(slot.load(Ordering::Acquire))))
            .collect();
        let splitter_rules = std::array::from_fn(|index| self.splitter_rule(index));
        let sequencer_steps = std::array::from_fn(|index| self.sequencer_step(index));
        let splitter_rest_enabled = if self.kind == ModuleKind::MidiSplitter {
            params.first().copied().unwrap_or(0.0) >= 0.5
        } else {
            self.splitter_rest_enabled()
        };
        let samples = self.sample_paths();
        ModuleState {
            kind: self.kind,
            params,
            channel_mask: self.channel_mask(),
            splitter_rules,
            splitter_rest_enabled,
            splitter_names: self.splitter_names(),
            sequencer_steps,
            wavetable: self.wavetable_path(),
            fm_wavetables: self.fm_wavetable_paths(),
            theme_color: self.theme_color(),
            sample: samples[0].clone(),
            samples,
        }
    }

    /// Custom theme color of a Wavetable module (`None` = default crimson accent).
    pub fn theme_color(&self) -> Option<[u8; 3]> {
        decode_theme_color(self.theme_color.load(Ordering::Acquire))
    }

    /// Replaces the full state (parameters + module-specific configuration). Ignores states of a
    /// different kind.
    pub fn set_state(&self, state: &ModuleState) -> bool {
        if state.kind != self.kind {
            return false;
        }
        let state = state.clone().sanitized();
        let descriptors = self.kind.parameters();
        for (index, slot) in self.parameters.iter().enumerate() {
            let fallback = descriptors
                .get(index)
                .map(|descriptor| sanitize_normalized(descriptor.default_normalized))
                .unwrap_or(0.0);
            let value = state
                .params
                .get(index)
                .copied()
                .filter(|value| value.is_finite())
                .map(sanitize_normalized)
                .unwrap_or(fallback);
            slot.store(value.to_bits(), Ordering::Release);
        }
        self.channel_mask.store(u32::from(state.channel_mask), Ordering::Release);
        for (index, rule) in state.splitter_rules.iter().enumerate() {
            self.set_splitter_rule(index, *rule);
        }
        self.splitter_rest_enabled
            .store(state.splitter_rest_enabled, Ordering::Release);
        if let Ok(mut names) = self.splitter_names.lock() {
            *names = state.splitter_names.clone();
        }
        for (index, slot) in self.sequencer_steps.iter().enumerate() {
            let value = sanitize_normalized(state.sequencer_steps[index]);
            slot.store(value.to_bits(), Ordering::Release);
        }
        if let Ok(mut wavetable) = self.wavetable.lock() {
            *wavetable = state.wavetable.clone();
        }
        if let Ok(mut fm_wavetables) = self.fm_wavetables.lock() {
            *fm_wavetables = state.fm_wavetables.clone();
        }
        self.theme_color
            .store(encode_theme_color(state.theme_color), Ordering::Release);
        if let Ok(mut sample) = self.sample_path.lock() {
            *sample = state.samples.clone();
        }
        true
    }
}

/// Transport information forwarded from the DAW to modules and hosted plugins.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportState {
    pub playing: bool,
    pub recording: bool,
    /// Tempo in beats per minute (falls back to 120 when unknown).
    pub tempo: f64,
    pub time_sig_numerator: u32,
    pub time_sig_denominator: u32,
    /// Song position in samples.
    pub pos_samples: i64,
    /// Song position in quarter notes.
    pub pos_beats: f64,
}

impl Default for TransportState {
    fn default() -> Self {
        Self {
            playing: false,
            recording: false,
            tempo: 120.0,
            time_sig_numerator: 4,
            time_sig_denominator: 4,
            pos_samples: 0,
            pos_beats: 0.0,
        }
    }
}

impl TransportState {
    /// Sanitizes values (finite positive tempo, non-zero time signature).
    pub fn sanitized(self) -> Self {
        let tempo = if self.tempo.is_finite() && self.tempo > 0.0 {
            self.tempo.clamp(1.0, 999.0)
        } else {
            120.0
        };
        let numerator = if self.time_sig_numerator == 0 {
            4
        } else {
            self.time_sig_numerator.min(64)
        };
        let denominator = if self.time_sig_denominator == 0 {
            4
        } else {
            self.time_sig_denominator.min(64)
        };
        let pos_samples = if self.pos_samples >= 0 { self.pos_samples } else { 0 };
        let pos_beats = if self.pos_beats.is_finite() {
            self.pos_beats.max(0.0)
        } else {
            0.0
        };
        Self {
            playing: self.playing,
            recording: self.recording,
            tempo,
            time_sig_numerator: numerator,
            time_sig_denominator: denominator,
            pos_samples,
            pos_beats,
        }
    }
}

/// One block handed to a built-in module on the audio thread. All slices are preallocated by the
/// compiled graph; implementations must not allocate, lock, log or panic.
pub struct ModuleProcessContext<'a, 'b, 'c, 'd, 'e> {
    pub transport: TransportState,
    pub sample_rate: f64,
    pub num_samples: usize,
    /// Final normalized parameter values for this block (modulations/macros already applied).
    pub parameters: &'a [f32],
    pub inputs: &'b [AudioInputBus<'b>],
    pub outputs: &'c mut [AudioOutputBus<'c>],
    /// Preallocated MIDI input buffers, one per MIDI input port.
    pub midi_in: &'d [Vec<MidiEvent>],
    /// Preallocated MIDI output buffers, one per MIDI output port (cleared by the graph).
    pub midi_out: &'e mut [Vec<MidiEvent>],
}

/// Trait implemented by every built-in module: ports, parameters, realtime processing and state.
pub trait BuiltinModule: Send {
    fn kind(&self) -> ModuleKind;
    fn ports(&self) -> ModulePorts {
        self.kind().ports()
    }
    fn parameters(&self) -> &'static [ModuleParamDescriptor] {
        self.kind().parameters()
    }
    /// Shared lock-free control block of this module.
    fn control(&self) -> Arc<ModuleControl>;
    /// Current module state (snapshot from the shared control block).
    fn state(&self) -> ModuleState;
    /// Restores a saved state (returns `false` if the kind does not match).
    fn set_state(&mut self, state: &ModuleState) -> bool;
    /// Prepares for processing (sample rate / max block size, resets internal state).
    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()>;
    /// Processes one block. Returns `false` on invalid buffers/sizes.
    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool;
    /// Releases held notes / resets transient state when playback stops or the graph is replaced.
    fn all_notes_off(&mut self);
    /// Reported latency in samples (0 for all built-in modules).
    fn latency_samples(&self) -> u32 {
        0
    }
}

fn validate_configure(sample_rate: f64, max_block_size: usize) -> Result<()> {
    if !sample_rate.is_finite() || sample_rate < 1_000.0 {
        return Err(HostError::InvalidState("invalid sample rate for built-in module"));
    }
    if max_block_size == 0 || max_block_size > (1 << 20) {
        return Err(HostError::InvalidState("invalid block size for built-in module"));
    }
    Ok(())
}

#[inline]
fn module_sanitize(value: f32) -> f32 {
    if value.is_finite() && (value == 0.0 || value.abs() >= f32::MIN_POSITIVE) {
        value
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------------------------
// LFO
// ---------------------------------------------------------------------------------------------

/// Synchronisation divisions of the LFO in quarter notes (1/4 = 1 beat).
const LFO_DIVISION_BEATS: [f64; 19] = [
    1.0,       // 1/4
    0.5,       // 1/8
    0.25,      // 1/16
    2.0,       // 1/2
    4.0,       // 1 measure (4/4 reference; adjusted to the transport signature)
    2.0 / 3.0, // 1/4T
    1.0 / 3.0, // 1/8T
    1.0 / 6.0, // 1/16T
    3.0,       // 1/2.
    1.5,       // 1/4.
    0.75,      // 1/8.
    0.375,     // 1/16.
    6.0,       // 1 measure dot (4/4 reference; adjusted to the transport signature)
    0.125,     // 1/32
    0.0625,    // 1/64
    0.1875,    // 1/32.
    0.09375,   // 1/64.
    1.0 / 12.0, // 1/32T
    1.0 / 24.0, // 1/64T
];

/// Length in quarter notes of one bar for the DAW time signature (`4/4` -> 4, `3/4` -> 3, `6/8`
/// -> 3, ...).
fn beats_per_bar(transport: &TransportState) -> f64 {
    let numerator = transport.time_sig_numerator.max(1) as f64;
    let denominator = transport.time_sig_denominator.max(1) as f64;
    (numerator * 4.0 / denominator).clamp(0.25, 64.0)
}

/// Length in quarter notes of a tempo division, resolving the bar-based entries (1 bar and its
/// dotted variant) against the current transport time signature.
fn division_beats(division: usize, transport: &TransportState) -> f64 {
    match division {
        4 => beats_per_bar(transport),
        12 => beats_per_bar(transport) * 1.5,
        other => LFO_DIVISION_BEATS.get(other).copied().unwrap_or(1.0),
    }
}

struct LfoModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    phase: f64,
    rng: u32,
    random_value: f32,
    smooth_from: f32,
    smooth_to: f32,
}

impl LfoModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        let phase = f64::from(control.parameter(5)); // phase de départ (id 5)
        let mut lfo = Self {
            control,
            sample_rate: 48_000.0,
            phase: phase.rem_euclid(1.0),
            rng: 0x1234_5678,
            random_value: 0.0,
            smooth_from: 0.0,
            smooth_to: 0.0,
        };
        lfo.reset_random();
        lfo
    }

    fn reset_random(&mut self) {
        self.rng = 0x1234_5678;
        self.random_value = self.next_random();
        self.smooth_from = self.random_value;
        self.smooth_to = self.next_random();
    }

    fn next_random(&mut self) -> f32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x.max(1);
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }

    fn waveform(&mut self, waveform: usize, phase: f64) -> f32 {
        match waveform {
            0 => (std::f64::consts::TAU * phase).sin() as f32,
            1 => {
                // Triangle: -1 at phase 0, +1 at phase 0.5.
                1.0 - 4.0 * ((phase - 0.5).abs() as f32)
            }
            2 => {
                // Saw Up / Ramp: climbs linearly then jumps back to the minimum.
                (2.0 * phase - 1.0) as f32
            }
            3 => {
                // Saw Down / Reverse Ramp: jumps to the maximum then falls linearly.
                (1.0 - 2.0 * phase) as f32
            }
            4 => {
                // Square / Pulse: alternates between +1 and -1 every half cycle.
                if phase < 0.5 {
                    1.0
                } else {
                    -1.0
                }
            }
            5 => {
                // Sample & Hold: holds a random value for the whole cycle.
                self.random_value
            }
            _ => {
                // Smooth Random / Noise: smoothly interpolates between random values.
                let t = phase.clamp(0.0, 1.0) as f32;
                let smooth = t * t * (3.0 - 2.0 * t);
                self.smooth_from + (self.smooth_to - self.smooth_from) * smooth
            }
        }
    }

    fn period_seconds(&self, parameters: &[f32], transport: &TransportState) -> f64 {
        if toggle(parameters, 2) {
            let division = discrete(parameters, 4, LFO_DIVISION_BEATS.len());
            let beats = division_beats(division, transport);
            let tempo = if transport.tempo.is_finite() && transport.tempo > 0.0 {
                transport.tempo
            } else {
                120.0
            };
            (60.0 / tempo) * beats
        } else {
            let descriptor = &LFO_PARAMS[2];
            let hz = descriptor.normalized_to_plain(param(parameters, 3));
            if hz.is_finite() && hz > 0.0 {
                1.0 / hz
            } else {
                1.0 / 2.0
            }
        }
    }
}

impl BuiltinModule for LfoModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Lfo
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        if !self.control.set_state(state) {
            return false;
        }
        self.phase = f64::from(param(&state.params, 5)).rem_euclid(1.0);
        true
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.phase = f64::from(self.control.parameter(5)).rem_euclid(1.0);
        self.reset_random();
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        if context.num_samples == 0 {
            return true;
        }
        if !self.sample_rate.is_finite() || self.sample_rate <= 0.0 {
            return false;
        }
        let parameters = context.parameters;
        let retrigger = toggle(parameters, 8);
        if retrigger {
            if let Some(midi_in) = context.midi_in.first() {
                let has_note_on = midi_in.iter().any(|event| {
                    matches!(
                        *event,
                        MidiEvent::NoteOn {
                            velocity,
                            ..
                        } if velocity > 0.0
                    )
                });
                if has_note_on {
                    self.phase = f64::from(param(parameters, 5)).rem_euclid(1.0);
                }
            }
        }
        let waveform = discrete(parameters, 1, LFO_WAVEFORM_LABELS.en.len());
        let polarity = discrete(parameters, 7, LFO_POLARITY_COUNT);
        let depth = param(parameters, 6);
        let period = self
            .period_seconds(parameters, &context.transport)
            .max(1.0 / self.sample_rate);
        let delta = context.num_samples as f64 / (period * self.sample_rate);

        // Compute the output for the current phase before advancing for this block. The depth
        // scales the waveform once around the 0.5 centre; the polarity selects which side of the
        // centre the modulation uses (Negative below, Centered both ways, Positive above).
        let wave = self.waveform(waveform, self.phase);
        let normalized = lfo_polarity_output(polarity, wave, depth);
        self.control.set_modulation(normalized);

        let mut new_phase = self.phase + delta;
        if new_phase >= 1.0 {
            let wraps = new_phase.floor() as i64;
            new_phase -= wraps as f64;
            if waveform == 5 || waveform == 6 {
                for _ in 0..wraps.min(64) {
                    if waveform == 5 {
                        self.random_value = self.next_random();
                    } else {
                        self.smooth_from = self.smooth_to;
                        self.smooth_to = self.next_random();
                    }
                }
            }
        }
        self.phase = new_phase.rem_euclid(1.0);
        self.control.set_phase(self.phase as f32);
        true
    }

    fn all_notes_off(&mut self) {
        // Audio thread: read the shared atomic directly (never allocate a state snapshot here).
        self.phase = f64::from(self.control.parameter(5)).rem_euclid(1.0);
    }
}

// ---------------------------------------------------------------------------------------------
// Step sequencer modulator
// ---------------------------------------------------------------------------------------------

/// Maps an absolute step counter to a step index for the selected direction. All modes are pure
/// functions of the counter, so transport jumps/loops re-sync cleanly and the audio thread keeps
/// no heap state.
/// Previous step counter within the direction cycle (handles the wrap from counter 0 to the end
/// of the previous cycle, including the ping-pong period).
fn previous_step_sequencer_counter(counter: u64, count: usize, direction: usize) -> u64 {
    let count = count.clamp(1, MODULE_SEQUENCER_MAX_STEPS) as u64;
    match direction {
        0 | 1 | 3 => {
            if counter == 0 {
                count - 1
            } else {
                counter - 1
            }
        }
        2 if count > 1 => {
            let period = 2 * count - 2;
            (counter % period + period - 1) % period
        }
        _ => 0,
    }
}

fn step_sequencer_step_index(counter: u64, count: usize, direction: usize) -> usize {
    let count = count.clamp(1, MODULE_SEQUENCER_MAX_STEPS) as u64;
    match direction {
        0 => (counter % count) as usize,
        1 => (count - 1 - (counter % count)) as usize,
        2 => {
            if count <= 1 {
                0
            } else {
                let period = 2 * count - 2;
                let position = counter % period;
                if position < count {
                    position as usize
                } else {
                    (period - position) as usize
                }
            }
        }
        _ => {
            // Deterministic per-step hash so Random works across transport jumps and loops.
            let mut x = counter
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(0xD1B5_4A32_D192_ED03);
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^= x >> 31;
            (x % count) as usize
        }
    }
}

struct StepSequencerModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    /// Free-running step clock (in steps) used when the DAW transport is stopped.
    free_clock: f64,
}

impl StepSequencerModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
            free_clock: 0.0,
        }
    }
}

impl BuiltinModule for StepSequencerModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::StepSequencer
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.free_clock = 0.0;
        self.control.set_modulation(0.0);
        self.control.set_phase(0.0);
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !self.sample_rate.is_finite() || self.sample_rate <= 0.0 {
            return false;
        }
        let parameters = context.parameters;
        let sync = toggle(parameters, 6);
        let division = discrete(parameters, 1, LFO_DIVISION_BEATS.len());
        let step_beats = division_beats(division, &context.transport);
        let tempo = if context.transport.tempo.is_finite() && context.transport.tempo > 0.0 {
            context.transport.tempo
        } else {
            120.0
        };
        let step_seconds = if sync {
            (60.0 / tempo) * step_beats
        } else {
            let frequency = STEP_SEQUENCER_PARAMS[6]
                .normalized_to_plain(param(parameters, 7));
            if frequency.is_finite() && frequency > 0.0 {
                1.0 / frequency
            } else {
                0.5
            }
        };
        let step_samples = (step_seconds * self.sample_rate).max(1.0);
        let step_count = STEP_SEQUENCER_PARAMS[1]
            .normalized_to_plain(param(parameters, 2))
            .round()
            .clamp(1.0, MODULE_SEQUENCER_MAX_STEPS as f64) as usize;
        let direction = discrete(parameters, 3, STEP_SEQUENCER_DIRECTION_LABELS.en.len());
        let smooth = param(parameters, 4);
        let amount = param(parameters, 5);

        let clock = if sync && context.transport.playing {
            // Grid-synced to the DAW transport position (in quarter notes).
            (context.transport.pos_beats / step_beats).max(0.0)
        } else {
            let clock = self.free_clock.max(0.0);
            self.free_clock = clock + n as f64 / step_samples;
            clock
        };
        let whole = clock.floor();
        let fraction = (clock - whole).clamp(0.0, 1.0) as f32;
        let counter = whole.max(0.0) as u64;
        let step_index = step_sequencer_step_index(counter, step_count, direction);
        // Step back one step inside the cycle (wrapping from step 0 to the last step of the
        // previous cycle) so smoothing also ramps across the loop boundary.
        let previous_counter = previous_step_sequencer_counter(counter, step_count, direction);
        let previous_index =
            step_sequencer_step_index(previous_counter, step_count, direction);
        let current_value = self.control.sequencer_step(step_index);
        let previous_value = self.control.sequencer_step(previous_index);
        let smoothed = if smooth <= 1e-6 {
            current_value
        } else {
            let t = (fraction / smooth).clamp(0.0, 1.0);
            previous_value + (current_value - previous_value) * t
        };
        let output = module_sanitize((smoothed * amount).clamp(0.0, 1.0));
        self.control.set_modulation(output);
        self.control
            .set_phase((step_index as f32 + 0.5) / MODULE_SEQUENCER_MAX_STEPS as f32);
        true
    }

    fn all_notes_off(&mut self) {
        self.free_clock = 0.0;
    }
}

// ---------------------------------------------------------------------------------------------
// ADSR envelope
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvelopeStage {
    Idle,
    Attack,
    Decay,
    Sustain,
    Release,
}

struct EnvelopeModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    stage: EnvelopeStage,
    level: f32,
    release_step: f32,
    /// Notes currently held, one 128-bit key mask per MIDI channel (ignores duplicate note-ons
    /// and orphan note-offs so the envelope cannot get stuck in Sustain).
    held_notes: [u128; 16],
    attack_curve: f32,
    decay_curve: f32,
    release_curve: f32,
    sustain: f32,
}

impl EnvelopeModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
            stage: EnvelopeStage::Idle,
            level: 0.0,
            release_step: 0.0,
            held_notes: [0u128; 16],
            attack_curve: 1.0,
            decay_curve: 1.0,
            release_curve: 1.0,
            sustain: 0.7,
        }
    }

    fn curve_exponent(normalized: f32) -> f32 {
        4.0f32.powf(2.0 * (sanitize_normalized(normalized) - 0.5)).clamp(0.2, 5.0)
    }

    fn output(&self) -> f32 {
        match self.stage {
            EnvelopeStage::Idle => 0.0,
            EnvelopeStage::Attack => self.level.clamp(0.0, 1.0).powf(self.attack_curve),
            EnvelopeStage::Decay => {
                let sustain = self.sustain.clamp(0.0, 1.0);
                let span = 1.0 - sustain;
                if span <= 1e-6 {
                    sustain
                } else {
                    let ratio = ((self.level - sustain) / span).clamp(0.0, 1.0);
                    sustain + span * ratio.powf(self.decay_curve)
                }
            }
            EnvelopeStage::Sustain => self.sustain.clamp(0.0, 1.0),
            EnvelopeStage::Release => {
                self.level.clamp(0.0, 1.0).powf(self.release_curve)
            }
        }
    }

    fn handle_event(&mut self, event: &MidiEvent, release_samples: f32) {
        match *event {
            MidiEvent::NoteOn {
                channel,
                key,
                velocity,
                ..
            } if velocity > 0.0 => {
                let channel = usize::from(channel.min(15));
                let key = key.min(127);
                self.held_notes[channel] |= 1u128 << key;
                self.stage = EnvelopeStage::Attack;
            }
            MidiEvent::NoteOn { channel, key, .. } | MidiEvent::NoteOff { channel, key, .. } => {
                let channel = usize::from(channel.min(15));
                let key = key.min(127);
                let bit = 1u128 << key;
                if self.held_notes[channel] & bit == 0 {
                    return;
                }
                self.held_notes[channel] &= !bit;
                if self.held_notes.iter().all(|mask| *mask == 0)
                    && matches!(
                        self.stage,
                        EnvelopeStage::Attack | EnvelopeStage::Decay | EnvelopeStage::Sustain
                    )
                {
                    self.stage = EnvelopeStage::Release;
                    self.release_step = if release_samples > 0.0 {
                        self.level.max(0.0) / release_samples
                    } else {
                        1.0
                    };
                    if self.level <= 0.0 {
                        self.stage = EnvelopeStage::Idle;
                    }
                }
            }
            MidiEvent::ControlChange {
                controller: 120 | 123,
                ..
            } => {
                self.held_notes = [0u128; 16];
                if self.stage != EnvelopeStage::Idle {
                    self.stage = EnvelopeStage::Release;
                    self.release_step = if release_samples > 0.0 {
                        self.level.max(0.0) / release_samples
                    } else {
                        1.0
                    };
                }
            }
            _ => {}
        }
    }
}

impl BuiltinModule for EnvelopeModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Envelope
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.stage = EnvelopeStage::Idle;
        self.level = 0.0;
        self.release_step = 0.0;
        self.held_notes = [0u128; 16];
        self.control.set_modulation(0.0);
        self.control.set_phase(0.0);
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !self.sample_rate.is_finite() || self.sample_rate <= 0.0 {
            return false;
        }
        let sr = self.sample_rate as f32;
        let parameters = context.parameters;
        let attack = ENVELOPE_PARAMS[0].normalized_to_plain(param(parameters, 1)) as f32;
        let decay = ENVELOPE_PARAMS[1].normalized_to_plain(param(parameters, 2)) as f32;
        let sustain = param(parameters, 3);
        let release = ENVELOPE_PARAMS[3].normalized_to_plain(param(parameters, 4)) as f32;
        self.sustain = sustain;
        self.attack_curve = Self::curve_exponent(param(parameters, 5));
        self.decay_curve = Self::curve_exponent(param(parameters, 6));
        self.release_curve = Self::curve_exponent(param(parameters, 7));

        let attack_samples = (attack.max(0.001) * sr).max(1.0);
        let decay_samples = (decay.max(0.001) * sr).max(1.0);
        let release_samples = (release.max(0.001) * sr).max(1.0);
        let attack_step = 1.0 / attack_samples;
        let decay_step = (1.0 - sustain) / decay_samples;

        let midi_in = context.midi_in.first().map(Vec::as_slice).unwrap_or(&[]);
        let mut event_index = 0usize;
        for sample in 0..n {
            while let Some(event) = midi_in.get(event_index) {
                if event.offset() as usize > sample {
                    break;
                }
                self.handle_event(event, release_samples);
                event_index += 1;
            }
            match self.stage {
                EnvelopeStage::Idle => {}
                EnvelopeStage::Attack => {
                    self.level += attack_step;
                    if self.level >= 1.0 {
                        self.level = 1.0;
                        self.stage = EnvelopeStage::Decay;
                    }
                }
                EnvelopeStage::Decay => {
                    self.level -= decay_step;
                    if self.level <= sustain {
                        self.level = sustain;
                        self.stage = EnvelopeStage::Sustain;
                    }
                }
                EnvelopeStage::Sustain => {
                    self.level = sustain;
                }
                EnvelopeStage::Release => {
                    self.level -= self.release_step;
                    if self.level <= 0.0 {
                        self.level = 0.0;
                        self.stage = EnvelopeStage::Idle;
                    }
                }
            }
        }
        // Handle events whose offset equals the block end (clamped by the graph to n - 1, but keep
        // robust against direct callers).
        while let Some(event) = midi_in.get(event_index) {
            self.handle_event(event, release_samples);
            event_index += 1;
        }
        let output = module_sanitize(self.output());
        self.control.set_modulation(output);
        self.control.set_phase(self.level.clamp(0.0, 1.0));
        true
    }

    fn all_notes_off(&mut self) {
        self.held_notes = [0u128; 16];
        if matches!(
            self.stage,
            EnvelopeStage::Attack | EnvelopeStage::Decay | EnvelopeStage::Sustain
        ) {
            self.stage = EnvelopeStage::Release;
            self.release_step = if self.sample_rate > 0.0 {
                self.level.max(0.0) / (0.01 * self.sample_rate as f32)
            } else {
                1.0
            };
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Filter
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    z1: f32,
    z2: f32,
}

impl BiquadState {
    #[inline]
    fn process(&mut self, coeffs: &BiquadCoeffs, input: f32) -> f32 {
        let output = coeffs.b0 * input + self.z1;
        // Flush subnormal state to zero so recursive filters never accumulate denormals.
        self.z1 = module_sanitize(coeffs.b1 * input - coeffs.a1 * output + self.z2);
        self.z2 = module_sanitize(coeffs.b2 * input - coeffs.a2 * output);
        output
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl BiquadCoeffs {
    fn design(kind: usize, cutoff_hz: f32, q: f32, sample_rate: f32) -> Self {
        let cutoff = cutoff_hz.clamp(10.0, sample_rate * 0.49);
        let w0 = std::f32::consts::TAU * cutoff / sample_rate;
        let cos = w0.cos();
        let sin = w0.sin();
        let q = q.max(0.05);
        let alpha = sin / (2.0 * q);
        let (b0, b1, b2) = match kind {
            1 => {
                // High-pass
                let b0 = (1.0 + cos) * 0.5;
                (b0, -(1.0 + cos), b0)
            }
            2 => {
                // Band-pass (constant 0 dB peak gain)
                (alpha, 0.0, -alpha)
            }
            3 => {
                // Notch
                (1.0, -2.0 * cos, 1.0)
            }
            _ => {
                // Low-pass
                let b0 = (1.0 - cos) * 0.5;
                (b0, 1.0 - cos, b0)
            }
        };
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos;
        let a2 = 1.0 - alpha;
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }
}

const FILTER_TYPE_COUNT: usize = 15;
const FILTER_TYPE_LOW_PASS: usize = 0;
const FILTER_TYPE_ANALOG: usize = 4;
const FILTER_TYPE_DIRTY: usize = 5;
const FILTER_TYPE_LADDER: usize = 6;
const FILTER_TYPE_DIGITAL: usize = 7;
const FILTER_TYPE_NOTCH_BLEND: usize = 8;
const FILTER_TYPE_BPN: usize = 9;
const FILTER_TYPE_DIODE: usize = 10;
const FILTER_TYPE_FORMANT: usize = 11;
const FILTER_TYPE_COMB: usize = 12;
const FILTER_TYPE_PHASER: usize = 13;
const FILTER_TYPE_SPECTRAL: usize = 14;
const FILTER_COMB_MAX_DELAY: usize = 4096;

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn formant_vowel(vowel_set: usize, vowel: usize) -> ([f32; 4], [f32; 4]) {
    const A_F: [f32; 4] = [800.0, 1150.0, 2900.0, 3900.0];
    const A_G: [f32; 4] = [1.0, 0.7, 0.35, 0.22];
    const O_F: [f32; 4] = [450.0, 800.0, 2830.0, 3800.0];
    const O_G: [f32; 4] = [1.0, 0.75, 0.28, 0.18];
    const I_F: [f32; 4] = [325.0, 700.0, 2530.0, 3500.0];
    const I_G: [f32; 4] = [1.0, 0.5, 0.32, 0.18];
    const E_F: [f32; 4] = [400.0, 1600.0, 2700.0, 3300.0];
    const E_G: [f32; 4] = [1.0, 0.65, 0.35, 0.2];
    const U_F: [f32; 4] = [350.0, 600.0, 2700.0, 3300.0];
    const U_G: [f32; 4] = [1.0, 0.55, 0.24, 0.14];
    match (vowel_set, vowel) {
        (0, 0) | (1, 0) => (A_F, A_G),
        (0, 1) => (O_F, O_G),
        (0, 2) => (I_F, I_G),
        (0, 3) => (E_F, E_G),
        (1, 1) => (I_F, I_G),
        (1, 2) => (U_F, U_G),
        _ => (O_F, O_G),
    }
}

/// Band-Pass / Peak / Notch morphing biquad with a shared denominator so intermediate morph
/// positions never lose volume. `morph` goes from 0 (band-pass) through 0.5 (peak) to 1 (notch).
fn design_bpn(morph: f32, cutoff_hz: f32, q: f32, sample_rate: f32) -> BiquadCoeffs {
    let cutoff = cutoff_hz.clamp(10.0, sample_rate * 0.49);
    let w0 = std::f32::consts::TAU * cutoff / sample_rate;
    let cos = w0.cos();
    let sin = w0.sin();
    let q = q.max(0.05);
    let alpha = sin / (2.0 * q);
    let a0 = 1.0 + alpha;
    let a1 = -2.0 * cos / a0;
    let a2 = (1.0 - alpha) / a0;
    let bp_b0 = alpha / a0;
    let bp_b1 = 0.0;
    let bp_b2 = -alpha / a0;
    let notch_b0 = 1.0 / a0;
    let notch_b1 = a1;
    let notch_b2 = 1.0 / a0;
    let peak_gain = (0.4 + q * 0.9).min(9.0);
    // Peak = dry + gain * band-pass, expressed over the same normalized denominator.
    let peak_b0 = 1.0 + peak_gain * bp_b0;
    let peak_b1 = a1;
    let peak_b2 = a2 + peak_gain * bp_b2;
    let morph = sanitize_normalized(morph);
    let (b0, b1, b2) = if morph <= 0.5 {
        let t = morph / 0.5;
        (
            lerp_f32(bp_b0, peak_b0, t),
            lerp_f32(bp_b1, peak_b1, t),
            lerp_f32(bp_b2, peak_b2, t),
        )
    } else {
        let t = (morph - 0.5) / 0.5;
        (
            lerp_f32(peak_b0, notch_b0, t),
            lerp_f32(peak_b1, notch_b1, t),
            lerp_f32(peak_b2, notch_b2, t),
        )
    };
    BiquadCoeffs {
        b0,
        b1,
        b2,
        a1,
        a2,
    }
}

struct FilterModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    /// Per-channel biquad states (up to four poles per channel for cascaded modes).
    state: [[BiquadState; 4]; 2],
    ladder_state: [[f32; 4]; 2],
    diode_state: [[f32; 4]; 2],
    formant_state: [[BiquadState; 4]; 2],
    comb_buffer: [Vec<f32>; 2],
    comb_write: [usize; 2],
    phaser_state: [[f32; 8]; 2],
    phaser_feedback: [f32; 2],
    spectral_state: [[BiquadState; 4]; 2],
    current_cutoff: f32,
    current_resonance: f32,
    current_drive: f32,
    current_morph: f32,
    current_spread: f32,
    current_transpose: f32,
    current_mix: f32,
    initialized: bool,
}

impl FilterModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
            state: [[BiquadState::default(); 4]; 2],
            ladder_state: [[0.0; 4]; 2],
            diode_state: [[0.0; 4]; 2],
            formant_state: [[BiquadState::default(); 4]; 2],
            comb_buffer: [
                vec![0.0; FILTER_COMB_MAX_DELAY],
                vec![0.0; FILTER_COMB_MAX_DELAY],
            ],
            comb_write: [0; 2],
            phaser_state: [[0.0; 8]; 2],
            phaser_feedback: [0.0; 2],
            spectral_state: [[BiquadState::default(); 4]; 2],
            current_cutoff: 0.5,
            current_resonance: 0.1,
            current_drive: 0.2,
            current_morph: 0.5,
            current_spread: 0.5,
            current_transpose: 0.5,
            current_mix: 0.5,
            initialized: false,
        }
    }

    fn reset_state(&mut self) {
        self.state = [[BiquadState::default(); 4]; 2];
        self.ladder_state = [[0.0; 4]; 2];
        self.diode_state = [[0.0; 4]; 2];
        self.formant_state = [[BiquadState::default(); 4]; 2];
        for buffer in &mut self.comb_buffer {
            buffer.fill(0.0);
        }
        self.comb_write = [0; 2];
        self.phaser_state = [[0.0; 8]; 2];
        self.phaser_feedback = [0.0; 2];
        self.spectral_state = [[BiquadState::default(); 4]; 2];
    }
}

impl BuiltinModule for FilterModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Filter
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.reset_state();
        self.initialized = false;
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if context.outputs.is_empty() || !self.sample_rate.is_finite() || self.sample_rate <= 0.0 {
            return false;
        }
        let parameters = context.parameters;
        let filter_kind = discrete(parameters, 1, FILTER_TYPE_COUNT);
        let cutoff_norm = param(parameters, 2);
        let resonance_norm = param(parameters, 3);
        let slope_24 = toggle(parameters, 4);
        let drive_norm = param(parameters, 5);
        let morph_norm = param(parameters, 6);
        let spread_norm = param(parameters, 7);
        let transpose_norm = param(parameters, 8);
        let mix_norm = param(parameters, 9);
        let vowel_set = discrete(parameters, 10, 2);
        let diode_variant = discrete(parameters, 11, 2);
        let phaser_variant = discrete(parameters, 12, 2);
        if !self.initialized {
            self.current_cutoff = cutoff_norm;
            self.current_resonance = resonance_norm;
            self.current_drive = drive_norm;
            self.current_morph = morph_norm;
            self.current_spread = spread_norm;
            self.current_transpose = transpose_norm;
            self.current_mix = mix_norm;
            self.initialized = true;
        } else {
            // One-pole smoothing at control rate avoids clicks when parameters are modulated.
            self.current_cutoff += (cutoff_norm - self.current_cutoff) * 0.25;
            self.current_resonance += (resonance_norm - self.current_resonance) * 0.25;
            self.current_drive += (drive_norm - self.current_drive) * 0.25;
            self.current_morph += (morph_norm - self.current_morph) * 0.25;
            self.current_spread += (spread_norm - self.current_spread) * 0.25;
            self.current_transpose += (transpose_norm - self.current_transpose) * 0.25;
            self.current_mix += (mix_norm - self.current_mix) * 0.25;
        }
        let sr = self.sample_rate as f32;
        let cutoff_hz = FILTER_PARAMS[1].normalized_to_plain(self.current_cutoff) as f32;
        let resonance = sanitize_normalized(self.current_resonance);
        let q = (0.5 * 40.0f32.powf(resonance)).max(0.05);
        let drive = sanitize_normalized(self.current_drive);
        let morph = sanitize_normalized(self.current_morph);
        let spread = sanitize_normalized(self.current_spread);
        let transpose_semitones =
            FILTER_PARAMS[7].normalized_to_plain(self.current_transpose) as f32;
        let transpose_factor = 2.0f32.powf(transpose_semitones / 12.0);
        let mix = sanitize_normalized(self.current_mix);
        let stages = if slope_24 { 2usize } else { 1usize };
        let input_channels = context.inputs.first().map(|bus| bus.channels).unwrap_or(&[]);
        let Some(output_bus) = context.outputs.first_mut() else {
            return false;
        };
        let output_channels = output_bus.channels.len();

        match filter_kind {
            FILTER_TYPE_ANALOG => {
                let coeffs = BiquadCoeffs::design(
                    FILTER_TYPE_LOW_PASS,
                    cutoff_hz,
                    q * 0.9,
                    sr,
                );
                let pre_gain = 1.0 + drive * 1.5;
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let mut value = (input * pre_gain).tanh();
                        for state in self.state[ch].iter_mut().take(stages) {
                            value = state.process(&coeffs, value);
                        }
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_DIRTY => {
                let coeffs = BiquadCoeffs::design(
                    FILTER_TYPE_LOW_PASS,
                    cutoff_hz,
                    q * 1.15,
                    sr,
                );
                let pre_gain = 1.0 + drive * 8.0;
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let clipped = (input * pre_gain).tanh();
                        let mut value = (clipped + 0.35 * clipped * clipped * clipped)
                            .clamp(-1.2, 1.2);
                        for state in self.state[ch].iter_mut().take(stages) {
                            value = state.process(&coeffs, value);
                        }
                        value = (value * (1.0 + drive * 1.5)).tanh();
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_LADDER => {
                let fc = cutoff_hz.clamp(10.0, sr * 0.45);
                let g = (1.0 - (-std::f32::consts::TAU * fc / sr).exp()).clamp(0.001, 0.99);
                let pole_count = if slope_24 { 4usize } else { 2usize };
                let feedback_gain = resonance * 4.2;
                let pre_gain = 1.0 + drive * 2.0;
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let last = self.ladder_state[ch][pole_count - 1];
                        let mut value = (input * pre_gain - last * feedback_gain).tanh();
                        for state in self.ladder_state[ch].iter_mut().take(pole_count) {
                            *state += g * (value - *state);
                            value = *state;
                        }
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_DIGITAL => {
                let coeffs = BiquadCoeffs::design(
                    FILTER_TYPE_LOW_PASS,
                    cutoff_hz,
                    (q * 1.15).min(30.0),
                    sr,
                );
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let mut value = input;
                        for state in self.state[ch].iter_mut().take(stages) {
                            value = state.process(&coeffs, value);
                        }
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_NOTCH_BLEND => {
                let coeffs_lp = BiquadCoeffs::design(FILTER_TYPE_LOW_PASS, cutoff_hz, q, sr);
                let coeffs_hp = BiquadCoeffs::design(1, cutoff_hz, q, sr);
                let blend = 0.5 * morph;
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let mut lp = input;
                        for state in self.state[ch].iter_mut().take(stages) {
                            lp = state.process(&coeffs_lp, lp);
                        }
                        let mut hp = input;
                        for state in self.state[ch][2..2 + stages].iter_mut() {
                            hp = state.process(&coeffs_hp, hp);
                        }
                        let notch = lp + hp;
                        let value = notch * (1.0 - blend) + input * blend;
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_BPN => {
                let coeffs = design_bpn(morph, cutoff_hz, q, sr);
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let value = self.state[ch][0].process(&coeffs, input);
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_DIODE => {
                let fc = cutoff_hz.clamp(10.0, sr * 0.45);
                let g = (1.0 - (-std::f32::consts::TAU * fc / sr).exp()).clamp(0.001, 0.99);
                let pole_count = if slope_24 { 4usize } else { 2usize };
                let feedback_gain = resonance * if diode_variant == 0 { 3.8 } else { 4.4 };
                let saturation = 1.0 + drive * 2.5;
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let last = self.diode_state[ch][pole_count - 1];
                        let fb = (last * saturation).tanh();
                        let mut value = (input - fb * feedback_gain).tanh();
                        for state in self.diode_state[ch].iter_mut().take(pole_count) {
                            *state += g * (value - *state);
                            value = *state;
                        }
                        let value = if diode_variant == 0 {
                            value * 1.1 + input * 0.35
                        } else {
                            value
                        };
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_FORMANT => {
                let position = morph * 3.0;
                let vowel_a = position.floor().min(2.0) as usize;
                let frac = position - vowel_a as f32;
                let (freq_a, gain_a) = formant_vowel(vowel_set, vowel_a);
                let (freq_b, gain_b) = formant_vowel(vowel_set, (vowel_a + 1).min(3));
                let cutoff_factor = (cutoff_hz / 1000.0).clamp(0.25, 4.0);
                let spacing = 0.6 + spread * 0.8;
                let mut coeffs = [[BiquadCoeffs::default(); 4]; 2];
                let mut gains = [0.0f32; 4];
                for index in 0..4 {
                    gains[index] = lerp_f32(gain_a[index], gain_b[index], frac);
                    let mut frequency = lerp_f32(freq_a[index], freq_b[index], frac);
                    frequency = 1000.0 + (frequency - 1000.0) * spacing;
                    frequency = (frequency * cutoff_factor * transpose_factor).clamp(60.0, sr * 0.45);
                    let formant_q = (3.0 + resonance * 22.0).clamp(0.5, 30.0);
                    for (ch, channel_coeffs) in coeffs.iter_mut().enumerate() {
                        let stereo = if ch == 1 {
                            1.0 + (spread - 0.5) * 0.04
                        } else {
                            1.0
                        };
                        channel_coeffs[index] =
                            BiquadCoeffs::design(2, frequency * stereo, formant_q, sr);
                    }
                }
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let mut value = 0.0f32;
                        for ((state, coeffs), gain) in self.formant_state[ch]
                            .iter_mut()
                            .zip(coeffs[ch].iter())
                            .zip(gains.iter())
                        {
                            value += state.process(coeffs, input) * gain;
                        }
                        let value = value * 1.5 + input * 0.05;
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_COMB => {
                let buffer_len = FILTER_COMB_MAX_DELAY;
                let base_delay =
                    (sr / cutoff_hz.max(20.0)).clamp(2.0, (buffer_len - 2) as f32);
                let feedback = resonance * 0.92;
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let stereo = if ch == 1 {
                            1.0 + (spread - 0.5) * 0.05
                        } else {
                            1.0
                        };
                        let delay = (base_delay * stereo).clamp(2.0, (buffer_len - 2) as f32);
                        let write_index = self.comb_write[ch];
                        let mut read_position = write_index as f32 - delay;
                        if read_position < 0.0 {
                            read_position += buffer_len as f32;
                        }
                        let i0 = (read_position.floor() as usize) % buffer_len;
                        let i1 = (i0 + 1) % buffer_len;
                        let frac = read_position - read_position.floor();
                        let delayed = {
                            let buffer = &self.comb_buffer[ch];
                            buffer[i0] * (1.0 - frac) + buffer[i1] * frac
                        };
                        let write_value = module_sanitize(input + delayed * feedback);
                        self.comb_buffer[ch][write_index] = write_value;
                        self.comb_write[ch] = (write_index + 1) % buffer_len;
                        let value = input * (1.0 - mix * 0.5) + delayed * mix;
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_PHASER => {
                let pole_count = if slope_24 { 8usize } else { 4usize };
                let feedback = (resonance * 0.85).min(0.85);
                let mut coeffs = [0.0f32; 2];
                let base_fc = cutoff_hz.clamp(20.0, sr * 0.45);
                for (ch, coeff) in coeffs.iter_mut().enumerate() {
                    let stereo = if ch == 1 {
                        1.0 + (spread - 0.5) * 0.15
                    } else {
                        1.0
                    };
                    let fc = (base_fc * stereo).clamp(20.0, sr * 0.46);
                    let t = (std::f32::consts::PI * fc / sr).tan();
                    *coeff = (t - 1.0) / (t + 1.0);
                }
                let polarity = if phaser_variant == 0 { 1.0f32 } else { -1.0f32 };
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let a = coeffs[ch];
                        let feedback_signal = (self.phaser_feedback[ch] * feedback).tanh();
                        let mut value = input + feedback_signal;
                        for state in self.phaser_state[ch].iter_mut().take(pole_count) {
                            let output = -a * value + *state;
                            *state = value + a * output;
                            value = output;
                        }
                        self.phaser_feedback[ch] = value;
                        let wet = value * polarity;
                        let value = input * (1.0 - mix * 0.5) + wet * mix;
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            FILTER_TYPE_SPECTRAL => {
                let base = (cutoff_hz * transpose_factor).clamp(40.0, sr * 0.3);
                let spacing = 0.7 + spread * 0.6;
                let tilt = (morph - 0.5) * 2.0;
                let band_q = (2.0 + resonance * 10.0).clamp(0.7, 14.0);
                let mut coeffs = [[BiquadCoeffs::default(); 4]; 2];
                let mut weights = [0.0f32; 4];
                for index in 0..4 {
                    let exponent = (index as f32 - 1.5) * spacing;
                    let ratio = 2.0f32.powf(exponent);
                    let weight =
                        (0.75 + tilt * (index as f32 - 1.5) / 1.5 * 0.65).clamp(0.15, 1.4);
                    weights[index] = weight;
                    for (ch, channel_coeffs) in coeffs.iter_mut().enumerate() {
                        let stereo = if ch == 1 {
                            1.0 + (spread - 0.5) * 0.04
                        } else {
                            1.0
                        };
                        let center = (base * ratio * stereo).clamp(20.0, sr * 0.46);
                        channel_coeffs[index] =
                            BiquadCoeffs::design(2, center, band_q, sr);
                    }
                }
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let mut wet = 0.0f32;
                        for ((state, coeffs), weight) in self.spectral_state[ch]
                            .iter_mut()
                            .zip(coeffs[ch].iter())
                            .zip(weights.iter())
                        {
                            wet += state.process(coeffs, input) * weight;
                        }
                        let value = input * (1.0 - mix) + wet * mix * 1.5;
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
            _ => {
                let coeffs = BiquadCoeffs::design(filter_kind, cutoff_hz, q, sr);
                for sample in 0..n {
                    for channel in 0..output_channels {
                        let input = input_channels
                            .get(channel)
                            .and_then(|data| data.get(sample))
                            .copied()
                            .unwrap_or(0.0);
                        let ch = channel.min(1);
                        let mut value = input;
                        for state in self.state[ch].iter_mut().take(stages) {
                            value = state.process(&coeffs, value);
                        }
                        if let Some(destination) = output_bus
                            .channels
                            .get_mut(channel)
                            .and_then(|data| data.get_mut(sample))
                        {
                            *destination = module_sanitize(value);
                        }
                    }
                }
            }
        }
        let _ = &self.control;
        true
    }

    fn all_notes_off(&mut self) {
        // Filter state is continuous; nothing note-related to reset.
    }
}

// ---------------------------------------------------------------------------------------------
// Utility (Ableton Live style: phase L/R, channel mode, width, mono, bass mono, balance, DC)
// ---------------------------------------------------------------------------------------------

struct UtilityModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    current_gain_l: f32,
    current_gain_r: f32,
    bass_low_l: f32,
    bass_low_r: f32,
    dc_prev_in_l: f32,
    dc_prev_in_r: f32,
    dc_prev_out_l: f32,
    dc_prev_out_r: f32,
    initialized: bool,
}

impl UtilityModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
            current_gain_l: 1.0,
            current_gain_r: 1.0,
            bass_low_l: 0.0,
            bass_low_r: 0.0,
            dc_prev_in_l: 0.0,
            dc_prev_in_r: 0.0,
            dc_prev_out_l: 0.0,
            dc_prev_out_r: 0.0,
            initialized: false,
        }
    }
}

impl BuiltinModule for UtilityModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Utility
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.initialized = false;
        self.bass_low_l = 0.0;
        self.bass_low_r = 0.0;
        self.dc_prev_in_l = 0.0;
        self.dc_prev_in_r = 0.0;
        self.dc_prev_out_l = 0.0;
        self.dc_prev_out_r = 0.0;
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if context.outputs.is_empty() {
            return false;
        }
        let parameters = context.parameters;
        let gain_db = UTILITY_PARAMS[0].normalized_to_plain(param(parameters, 1)) as f32;
        let gain = 10.0f32.powf(gain_db / 20.0);
        let balance = (param(parameters, 2) * 2.0 - 1.0).clamp(-1.0, 1.0);
        let phase_l = if toggle(parameters, 3) { -1.0 } else { 1.0 };
        let phase_r = if toggle(parameters, 6) { -1.0 } else { 1.0 };
        let mono = toggle(parameters, 4);
        let mute = toggle(parameters, 5);
        let channel_mode = discrete(parameters, 7, UTILITY_CHANNEL_MODE_LABELS.en.len());
        let width = UTILITY_PARAMS[7].normalized_to_plain(param(parameters, 8)) as f32;
        let bass_mono = toggle(parameters, 9);
        let bass_frequency =
            UTILITY_PARAMS[9].normalized_to_plain(param(parameters, 10)) as f32;
        let bass_audition = toggle(parameters, 11);
        let dc_filter = toggle(parameters, 12);
        let left_balance = if balance > 0.0 { 1.0 - balance } else { 1.0 };
        let right_balance = if balance < 0.0 { 1.0 + balance } else { 1.0 };
        let target_gain_l = if mute { 0.0 } else { gain * left_balance };
        let target_gain_r = if mute { 0.0 } else { gain * right_balance };
        if !self.initialized {
            self.current_gain_l = target_gain_l;
            self.current_gain_r = target_gain_r;
            self.initialized = true;
        }
        let start_l = self.current_gain_l;
        let start_r = self.current_gain_r;
        let step_l = (target_gain_l - start_l) / n as f32;
        let step_r = (target_gain_r - start_r) / n as f32;
        let sr = if self.sample_rate.is_finite() && self.sample_rate > 0.0 {
            self.sample_rate as f32
        } else {
            48_000.0
        };
        let bass_cutoff = bass_frequency.clamp(50.0, 500.0).min(sr * 0.45);
        let bass_coeff = 1.0 - (-std::f32::consts::TAU * bass_cutoff / sr).exp();
        let dc_coeff = (-std::f32::consts::TAU * 5.0 / sr).exp();
        if !dc_filter {
            self.dc_prev_in_l = 0.0;
            self.dc_prev_in_r = 0.0;
            self.dc_prev_out_l = 0.0;
            self.dc_prev_out_r = 0.0;
        }
        let input_channels = context.inputs.first().map(|bus| bus.channels).unwrap_or(&[]);
        let output_channels = &mut context.outputs[0].channels;
        let mut gain_l = start_l;
        let mut gain_r = start_r;
        for sample in 0..n {
            gain_l += step_l;
            gain_r += step_r;
            let mut left = input_channels
                .first()
                .and_then(|data| data.get(sample))
                .copied()
                .unwrap_or(0.0);
            let mut right = input_channels
                .get(1)
                .and_then(|data| data.get(sample))
                .copied()
                .unwrap_or(left);
            // Input phase inversion (left/right separately), then channel mode selection.
            left *= phase_l;
            right *= phase_r;
            match channel_mode {
                1 => right = left, // Left -> both outputs
                2 => left = right, // Right -> both outputs
                3 => std::mem::swap(&mut left, &mut right), // Swap
                _ => {}
            }
            // Stereo width (inactive when Left/Right channel mode is selected).
            if channel_mode == 0 || channel_mode == 3 {
                let mid = (left + right) * 0.5;
                let side = (left - right) * 0.5;
                // Classic mid/side width: the mid stays untouched and only the side is scaled.
                left = mid + side * width;
                right = mid - side * width;
            }
            if mono {
                let summed = (left + right) * 0.5;
                left = summed;
                right = summed;
            }
            // Bass mono low-band split. The filter always runs so toggling is click-free.
            self.bass_low_l = module_sanitize(self.bass_low_l + bass_coeff * (left - self.bass_low_l));
            self.bass_low_r = module_sanitize(self.bass_low_r + bass_coeff * (right - self.bass_low_r));
            if bass_audition {
                let low_mid = (self.bass_low_l + self.bass_low_r) * 0.5;
                left = low_mid;
                right = low_mid;
            } else if bass_mono {
                let low_mid = (self.bass_low_l + self.bass_low_r) * 0.5;
                left = (left - self.bass_low_l) + low_mid;
                right = (right - self.bass_low_r) + low_mid;
            }
            if dc_filter {
                let out_l = left - self.dc_prev_in_l + dc_coeff * self.dc_prev_out_l;
                self.dc_prev_in_l = left;
                self.dc_prev_out_l = out_l;
                let out_r = right - self.dc_prev_in_r + dc_coeff * self.dc_prev_out_r;
                self.dc_prev_in_r = right;
                self.dc_prev_out_r = out_r;
                left = out_l;
                right = out_r;
            }
            if let Some(channel) = output_channels.first_mut() {
                if let Some(slot) = channel.get_mut(sample) {
                    *slot = module_sanitize(left * gain_l);
                }
            }
            if let Some(channel) = output_channels.get_mut(1) {
                if let Some(slot) = channel.get_mut(sample) {
                    *slot = module_sanitize(right * gain_r);
                }
            }
        }
        self.current_gain_l = target_gain_l;
        self.current_gain_r = target_gain_r;
        let _ = &self.control;
        true
    }

    fn all_notes_off(&mut self) {}
}

// ---------------------------------------------------------------------------------------------
// MIDI channel selector
// ---------------------------------------------------------------------------------------------

const MIDI_NOTE_TABLE_INACTIVE: u8 = 0xFF;

struct MidiChannelSelectorModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    /// Output channel of each held note (indexed by input channel/key), so a note-off follows
    /// the channel mapping that was active at note-on even if the module is edited meanwhile.
    active: [u8; SPLITTER_NOTE_SLOTS],
}

impl MidiChannelSelectorModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
            active: [MIDI_NOTE_TABLE_INACTIVE; SPLITTER_NOTE_SLOTS],
        }
    }
}

impl BuiltinModule for MidiChannelSelectorModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::MidiChannelSelector
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.active = [MIDI_NOTE_TABLE_INACTIVE; SPLITTER_NOTE_SLOTS];
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        if context.num_samples == 0 {
            return true;
        }
        if context.midi_out.is_empty() {
            return false;
        }
        let parameters = context.parameters;
        let remap_mode = toggle(parameters, 1);
        let remap_in = discrete(parameters, 2, 16) as u8;
        let remap_out = discrete(parameters, 3, 16) as u8;
        let mask = self.control.channel_mask();
        let mapped_channel = |channel: u8| -> Option<u8> {
            if remap_mode {
                Some(if channel == remap_in { remap_out } else { channel })
            } else if mask & (1u16 << channel) != 0 {
                Some(channel)
            } else {
                None
            }
        };
        let input = context.midi_in.first().map(Vec::as_slice).unwrap_or(&[]);
        let output = &mut context.midi_out[0];
        for &event in input {
            if output.len() >= MODULE_MIDI_CAPACITY || output.len() >= output.capacity() {
                break;
            }
            let channel = event.channel().min(15);
            self.control.set_midi_input_channel(channel);
            match event {
                MidiEvent::NoteOn { velocity, key, .. } if velocity > 0.0 => {
                    let Some(mapped) = mapped_channel(channel) else {
                        continue;
                    };
                    let key = key.min(127);
                    self.active[usize::from(channel) * 128 + usize::from(key)] = mapped;
                    output.push(event.with_channel(mapped).with_key(key));
                }
                MidiEvent::NoteOn { key, .. } | MidiEvent::NoteOff { key, .. } => {
                    let key = key.min(127);
                    let slot = usize::from(channel) * 128 + usize::from(key);
                    let stored = self.active[slot];
                    let mapped = if stored != MIDI_NOTE_TABLE_INACTIVE {
                        self.active[slot] = MIDI_NOTE_TABLE_INACTIVE;
                        stored
                    } else {
                        let Some(mapped) = mapped_channel(channel) else {
                            continue;
                        };
                        mapped
                    };
                    let mapped_event = match event {
                        MidiEvent::NoteOff { .. } => event.with_channel(mapped).with_key(key),
                        _ => MidiEvent::note_off(event.offset(), mapped, key),
                    };
                    output.push(mapped_event);
                }
                _ => {
                    if let Some(mapped) = mapped_channel(channel) {
                        output.push(event.with_channel(mapped));
                    }
                }
            }
        }
        true
    }

    fn all_notes_off(&mut self) {
        self.active = [MIDI_NOTE_TABLE_INACTIVE; SPLITTER_NOTE_SLOTS];
    }
}

// ---------------------------------------------------------------------------------------------
// MIDI splitter
// ---------------------------------------------------------------------------------------------

struct MidiSplitterModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    /// Per (channel, key) routing mask of a held note; `SPLITTER_ROUTE_ACTIVE` marks an active
    /// note (even when its mask is 0), so the matching note-off never falls back to other rules.
    routes: [u8; SPLITTER_NOTE_SLOTS],
}

impl MidiSplitterModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
            routes: [0; SPLITTER_NOTE_SLOTS],
        }
    }

    #[inline]
    fn route_index(channel: u8, key: u8) -> usize {
        usize::from(channel.min(15)) * 128 + usize::from(key.min(127))
    }

    fn store_route(&mut self, channel: u8, key: u8, outputs: u8) {
        let mask = outputs & ((1u8 << MODULE_SPLITTER_OUTPUT_COUNT) - 1);
        self.routes[Self::route_index(channel, key)] = SPLITTER_ROUTE_ACTIVE | mask;
    }

    fn take_route(&mut self, channel: u8, key: u8) -> Option<u8> {
        let slot = &mut self.routes[Self::route_index(channel, key)];
        let entry = *slot;
        if entry & SPLITTER_ROUTE_ACTIVE == 0 {
            return None;
        }
        *slot = 0;
        Some(entry & !SPLITTER_ROUTE_ACTIVE)
    }

    fn route_note_off(
        &mut self,
        rules: &[SplitterRule; MODULE_SPLITTER_RULE_COUNT],
        rest_enabled: bool,
        channel: u8,
        key: u8,
        event: MidiEvent,
        outputs: &mut [Vec<MidiEvent>],
    ) {
        if let Some(mask) = self.take_route(channel, key) {
            Self::push_to_outputs(outputs, mask, event);
            return;
        }
        // No recorded note-on (e.g. graph started while key was held): still route note-offs to
        // matching outputs so no plugin keeps a stuck note.
        let mut mask = 0u8;
        for (index, rule) in rules.iter().enumerate() {
            if rule.enabled
                && rule.notes
                && rule.channel_mask & (1u16 << channel.min(15)) != 0
                && key >= rule.key_min
                && key <= rule.key_max
            {
                mask |= 1u8 << index;
            }
        }
        if mask == 0 && rest_enabled {
            mask |= 1u8 << MODULE_SPLITTER_RULE_COUNT;
        }
        Self::push_to_outputs(outputs, mask, event);
    }

    fn route_mask(&self, rules: &[SplitterRule; MODULE_SPLITTER_RULE_COUNT], rest: bool, event: &MidiEvent) -> u8 {
        let mut mask = 0u8;
        for (index, rule) in rules.iter().enumerate() {
            if rule.matches(event) {
                mask |= 1u8 << index;
            }
        }
        if mask == 0 && rest {
            mask |= 1u8 << MODULE_SPLITTER_RULE_COUNT;
        }
        mask
    }

    fn push_to_outputs(outputs: &mut [Vec<MidiEvent>], mask: u8, event: MidiEvent) {
        for port in 0..MODULE_SPLITTER_OUTPUT_COUNT {
            if mask & (1u8 << port) == 0 {
                continue;
            }
            if let Some(buffer) = outputs.get_mut(port) {
                if buffer.len() < MODULE_MIDI_CAPACITY && buffer.len() < buffer.capacity() {
                    buffer.push(event);
                }
            }
        }
    }
}

impl BuiltinModule for MidiSplitterModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::MidiSplitter
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.routes = [0; SPLITTER_NOTE_SLOTS];
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        if context.num_samples == 0 {
            return true;
        }
        if context.midi_out.len() < MODULE_SPLITTER_OUTPUT_COUNT {
            return false;
        }
        // The exposed parameter is the single source of truth (it can be macro-modulated).
        let rest_enabled = toggle(context.parameters, 1);
        let rules: [SplitterRule; MODULE_SPLITTER_RULE_COUNT] =
            std::array::from_fn(|index| self.control.splitter_rule(index));
        let input = context.midi_in.first().map(Vec::as_slice).unwrap_or(&[]);
        let outputs = &mut *context.midi_out;
        for &event in input {
            match event {
                MidiEvent::NoteOn {
                    channel,
                    key,
                    velocity,
                    ..
                } if velocity > 0.0 => {
                    let velocity_byte = if velocity.is_finite() {
                        (velocity.clamp(0.0, 1.0) * 127.0).round() as u8
                    } else {
                        0
                    };
                    self.control
                        .set_splitter_input_monitor(key.min(127), velocity_byte);
                    let mask = self.route_mask(&rules, rest_enabled, &event);
                    self.store_route(channel, key, mask);
                    Self::push_to_outputs(outputs, mask, event);
                }
                MidiEvent::NoteOn { channel, key, .. } => {
                    // Velocity-zero note-on behaves as a note-off and follows the same route.
                    let off = MidiEvent::note_off(event.offset(), channel, key);
                    self.route_note_off(&rules, rest_enabled, channel, key, off, outputs);
                }
                MidiEvent::NoteOff { channel, key, .. } => {
                    self.route_note_off(&rules, rest_enabled, channel, key, event, outputs);
                }
                _ => {
                    let mask = self.route_mask(&rules, rest_enabled, &event);
                    Self::push_to_outputs(outputs, mask, event);
                }
            }
        }
        true
    }

    fn all_notes_off(&mut self) {
        self.routes = [0; SPLITTER_NOTE_SLOTS];
    }
}

// ---------------------------------------------------------------------------------------------
// MIDI transpose / velocity
// ---------------------------------------------------------------------------------------------

struct MidiTransposeVelocityModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    /// Output key of each held note (indexed by input channel/key), so note-offs and pressure
    /// follow the transposition that was active at note-on even if the module is edited meanwhile.
    active: [u8; SPLITTER_NOTE_SLOTS],
}

impl MidiTransposeVelocityModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
            active: [MIDI_NOTE_TABLE_INACTIVE; SPLITTER_NOTE_SLOTS],
        }
    }
}

impl BuiltinModule for MidiTransposeVelocityModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::MidiTransposeVelocity
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.active = [MIDI_NOTE_TABLE_INACTIVE; SPLITTER_NOTE_SLOTS];
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        if context.num_samples == 0 {
            return true;
        }
        if context.midi_out.is_empty() {
            return false;
        }
        let parameters = context.parameters;
        let semitones = MIDI_TRANSPOSE_VELOCITY_PARAMS[0]
            .normalized_to_plain(param(parameters, 1))
            .round() as i32;
        let octaves = MIDI_TRANSPOSE_VELOCITY_PARAMS[1]
            .normalized_to_plain(param(parameters, 2))
            .round() as i32;
        let key_min = MIDI_TRANSPOSE_VELOCITY_PARAMS[2]
            .normalized_to_plain(param(parameters, 3))
            .round()
            .clamp(0.0, 127.0) as i32;
        let key_max = MIDI_TRANSPOSE_VELOCITY_PARAMS[3]
            .normalized_to_plain(param(parameters, 4))
            .round()
            .clamp(0.0, 127.0) as i32;
        let (key_min, key_max) = if key_min <= key_max {
            (key_min, key_max)
        } else {
            (key_max, key_min)
        };
        let velocity_curve = param(parameters, 5);
        let velocity_exponent =
            4.0f32.powf(2.0 * (velocity_curve - 0.5)).clamp(0.2, 5.0);
        let offset = semitones + octaves * 12;
        let transpose_key = |input_key: i32| -> Option<u8> {
            if input_key < key_min || input_key > key_max {
                None
            } else {
                Some((input_key + offset).clamp(0, 127) as u8)
            }
        };
        let input = context.midi_in.first().map(Vec::as_slice).unwrap_or(&[]);
        let output = &mut context.midi_out[0];
        for &event in input {
            if output.len() >= MODULE_MIDI_CAPACITY || output.len() >= output.capacity() {
                break;
            }
            match event {
                MidiEvent::NoteOn {
                    channel,
                    key,
                    velocity,
                    ..
                } if velocity > 0.0 => {
                    let channel = channel.min(15);
                    let input_key = i32::from(key.min(127));
                    let slot = usize::from(channel) * 128 + input_key as usize;
                    let Some(transposed_key) = transpose_key(input_key) else {
                        // Filtered duplicate NoteOn: leave any held mapping intact so its
                        // later NoteOff can still release the downstream note.
                        continue;
                    };
                    let new_key = if self.active[slot] != MIDI_NOTE_TABLE_INACTIVE {
                        self.active[slot]
                    } else {
                        self.active[slot] = transposed_key;
                        transposed_key
                    };
                    let velocity = if velocity.is_finite() {
                        velocity.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    output.push(
                        event
                            .with_key(new_key)
                            .with_velocity(velocity.powf(velocity_exponent)),
                    );
                }
                MidiEvent::NoteOn { channel, key, .. } | MidiEvent::NoteOff { channel, key, .. } => {
                    let channel = channel.min(15);
                    let input_key = i32::from(key.min(127));
                    let slot = usize::from(channel) * 128 + input_key as usize;
                    let stored = self.active[slot];
                    let new_key = if stored != MIDI_NOTE_TABLE_INACTIVE {
                        self.active[slot] = MIDI_NOTE_TABLE_INACTIVE;
                        stored
                    } else {
                        let Some(new_key) = transpose_key(input_key) else {
                            continue;
                        };
                        new_key
                    };
                    let mapped_event = match event {
                        MidiEvent::NoteOff { .. } => event.with_key(new_key),
                        _ => MidiEvent::note_off(event.offset(), event.channel(), new_key),
                    };
                    output.push(mapped_event);
                }
                _ if event.key().is_some() => {
                    let channel = event.channel().min(15);
                    let input_key = i32::from(event.key().unwrap_or(0).min(127));
                    let slot = usize::from(channel) * 128 + input_key as usize;
                    let stored = self.active[slot];
                    let new_key = if stored != MIDI_NOTE_TABLE_INACTIVE {
                        stored
                    } else {
                        let Some(new_key) = transpose_key(input_key) else {
                            continue;
                        };
                        new_key
                    };
                    output.push(event.with_key(new_key));
                }
                _ => output.push(event),
            }
        }
        true
    }

    fn all_notes_off(&mut self) {
        self.active = [MIDI_NOTE_TABLE_INACTIVE; SPLITTER_NOTE_SLOTS];
    }
}

// ---------------------------------------------------------------------------------------------
// MIDI arpeggiator
// ---------------------------------------------------------------------------------------------

/// Step lengths in quarter-note beats for the Rate list (8/1 down to 1/128).
const ARP_RATE_BEATS: [f64; 11] = [
    32.0, 16.0, 8.0, 4.0, 2.0, 1.0, 0.5, 0.25, 0.125, 0.0625, 0.03125,
];
const ARP_MAX_CHORD: usize = 16;
const ARP_MAX_OCTAVES: usize = 8;
const ARP_MAX_SEQUENCE: usize = ARP_MAX_CHORD * ARP_MAX_OCTAVES * 2;
const ARP_MAX_ACTIVE_NOTES: usize = 32;
const ARP_RNG_SEED: u32 = 0x1234_5678;

#[derive(Clone, Copy, Default)]
struct ArpChordNote {
    key: u8,
    channel: u8,
    velocity: f32,
}

#[derive(Clone, Copy, Default)]
struct ArpSeqNote {
    key: u8,
    channel: u8,
    velocity: f32,
}

#[derive(Clone, Copy, Default)]
struct ActiveNote {
    active: bool,
    channel: u8,
    key: u8,
    /// Absolute internal sample time at which the matching note-off must be emitted.
    end_time: f64,
}

/// Structural key of a generated sequence. A change forces an immediate rebuild; random
/// permutations are redrawn at cycle boundaries according to the once/non-once mode.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ArpSeqKey {
    chord_version: u64,
    note_order: u8,
    octave_order: u8,
    octaves: u8,
    octaves_random: u8,
    velocity_mode: u8,
    velocity_fixed: u8,
}

#[derive(Clone, Copy)]
struct ArpParams {
    rate: usize,
    time_type: usize,
    note_order: usize,
    octave_order: usize,
    velocity_mode: usize,
    speed: f64,
    octaves: usize,
    octaves_random: usize,
    velocity_scale: f64,
    velocity_random: f64,
    gate: f64,
    gate_random: f64,
    shift: f64,
    shift_random: f64,
    swing: f64,
    swing_random: f64,
    note_probability: f64,
    velocity_fixed: u8,
    transpose: i32,
    rest: usize,
    restart: bool,
    latch: bool,
}

impl ArpParams {
    fn from_parameters(parameters: &[f32]) -> Self {
        let speed = ARP_PARAMS[5]
            .normalized_to_plain(param(parameters, 6))
            .clamp(0.25, 4.0);
        let octaves = ARP_PARAMS[6]
            .normalized_to_plain(param(parameters, 7))
            .round()
            .clamp(1.0, 5.0) as usize;
        let octaves_random = ARP_PARAMS[7]
            .normalized_to_plain(param(parameters, 8))
            .round()
            .clamp(0.0, 4.0) as usize;
        let velocity_scale = ARP_PARAMS[8]
            .normalized_to_plain(param(parameters, 9))
            .clamp(-1.0, 1.0);
        let velocity_random = ARP_PARAMS[9]
            .normalized_to_plain(param(parameters, 10))
            .clamp(0.0, 1.0);
        let gate = ARP_PARAMS[10]
            .normalized_to_plain(param(parameters, 11))
            .clamp(0.01, 2.0);
        let gate_random = ARP_PARAMS[11]
            .normalized_to_plain(param(parameters, 12))
            .clamp(0.0, 1.0);
        let shift = ARP_PARAMS[12]
            .normalized_to_plain(param(parameters, 13))
            .clamp(-0.5, 0.5);
        let shift_random = ARP_PARAMS[13]
            .normalized_to_plain(param(parameters, 14))
            .clamp(0.0, 1.0);
        let swing = ARP_PARAMS[14]
            .normalized_to_plain(param(parameters, 15))
            .clamp(0.0, 1.0);
        let swing_random = ARP_PARAMS[15]
            .normalized_to_plain(param(parameters, 16))
            .clamp(0.0, 1.0);
        let note_probability = ARP_PARAMS[16]
            .normalized_to_plain(param(parameters, 17))
            .clamp(0.0, 1.0);
        let velocity_fixed = ARP_PARAMS[17]
            .normalized_to_plain(param(parameters, 18))
            .round()
            .clamp(0.0, 127.0) as u8;
        let transpose = ARP_PARAMS[18]
            .normalized_to_plain(param(parameters, 19))
            .round()
            .clamp(-36.0, 36.0) as i32;
        let rest = ARP_PARAMS[19]
            .normalized_to_plain(param(parameters, 20))
            .round()
            .clamp(0.0, 16.0) as usize;
        Self {
            rate: discrete(parameters, 1, ARP_RATE_BEATS.len()),
            time_type: discrete(parameters, 2, 3),
            note_order: discrete(parameters, 3, 18),
            octave_order: discrete(parameters, 4, 8),
            velocity_mode: discrete(parameters, 5, 7),
            speed,
            octaves,
            octaves_random,
            velocity_scale,
            velocity_random,
            gate,
            gate_random,
            shift,
            shift_random,
            swing,
            swing_random,
            note_probability,
            velocity_fixed,
            transpose,
            rest,
            restart: toggle(parameters, 21),
            latch: toggle(parameters, 22),
        }
    }

    /// Step duration in quarter-note beats (before conversion to samples).
    fn step_beats(&self) -> f64 {
        let base = ARP_RATE_BEATS.get(self.rate).copied().unwrap_or(0.25);
        let type_multiplier = match self.time_type {
            1 => 1.5,
            2 => 2.0 / 3.0,
            _ => 1.0,
        };
        (base * type_multiplier / self.speed.clamp(0.25, 4.0)).max(1.0e-5)
    }
}

#[derive(Clone, Copy)]
struct ArpTiming {
    block_clock: f64,
    block_start_beat: f64,
    beats_per_sample: f64,
    tempo: f64,
    sample_rate: f64,
}

impl ArpTiming {
    fn step_samples(&self, params: &ArpParams) -> f64 {
        params.step_beats() / self.beats_per_sample
    }
}

struct ArpModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    rng: u32,
    /// Physically held keys (`128` bits as two 64-bit words) and how many are down.
    physical_low: u64,
    physical_high: u64,
    physical_count: usize,
    /// Active chord in played order (insertion order = As Played order).
    chord: [ArpChordNote; ARP_MAX_CHORD],
    chord_len: usize,
    chord_version: u64,
    prev_latch: bool,
    /// Sequencer state.
    running: bool,
    seq_pos: usize,
    rest_remaining: usize,
    cycle_ready: bool,
    sequence: [ArpSeqNote; ARP_MAX_SEQUENCE],
    sequence_len: usize,
    sequence_key: Option<ArpSeqKey>,
    sequence_built: bool,
    /// Timing state (`next_grid_time` is in beats when `sync_beats` else absolute samples).
    clock_samples: f64,
    sync_beats: bool,
    next_grid_time: f64,
    next_grid_parity: bool,
    next_step_prepared: bool,
    next_step_time: f64,
    next_step_swing_shorten_secs: f64,
    /// Transport discontinuity tracking.
    prev_playing: bool,
    prev_transport_pos_end: f64,
    /// Notes currently sounding and their scheduled note-off time.
    active: [ActiveNote; ARP_MAX_ACTIVE_NOTES],
}

impl ArpModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        let mut module = Self {
            control,
            sample_rate: 48_000.0,
            rng: ARP_RNG_SEED,
            physical_low: 0,
            physical_high: 0,
            physical_count: 0,
            chord: [ArpChordNote::default(); ARP_MAX_CHORD],
            chord_len: 0,
            chord_version: 0,
            prev_latch: false,
            running: false,
            seq_pos: 0,
            rest_remaining: 0,
            cycle_ready: false,
            sequence: [ArpSeqNote::default(); ARP_MAX_SEQUENCE],
            sequence_len: 0,
            sequence_key: None,
            sequence_built: false,
            clock_samples: 0.0,
            sync_beats: false,
            next_grid_time: 0.0,
            next_grid_parity: false,
            next_step_prepared: false,
            next_step_time: 0.0,
            next_step_swing_shorten_secs: 0.0,
            prev_playing: false,
            prev_transport_pos_end: 0.0,
            active: [ActiveNote::default(); ARP_MAX_ACTIVE_NOTES],
        };
        module.reset_runtime();
        module
    }

    fn reset_runtime(&mut self) {
        self.physical_low = 0;
        self.physical_high = 0;
        self.physical_count = 0;
        self.chord = [ArpChordNote::default(); ARP_MAX_CHORD];
        self.chord_len = 0;
        self.chord_version = self.chord_version.wrapping_add(1);
        self.prev_latch = false;
        self.running = false;
        self.seq_pos = 0;
        self.rest_remaining = 0;
        self.cycle_ready = false;
        self.sequence_len = 0;
        self.sequence_key = None;
        self.sequence_built = false;

        self.clock_samples = 0.0;
        self.sync_beats = false;
        self.next_grid_time = 0.0;
        self.next_grid_parity = false;
        self.next_step_prepared = false;
        self.next_step_time = 0.0;
        self.next_step_swing_shorten_secs = 0.0;
        self.prev_playing = false;
        self.prev_transport_pos_end = 0.0;
        self.active = [ActiveNote::default(); ARP_MAX_ACTIVE_NOTES];
    }

    fn next_random_u32(&mut self) -> u32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = if x == 0 { 0x9E37_79B9 } else { x };
        x
    }

    fn random_unit(&mut self) -> f64 {
        f64::from(self.next_random_u32()) / f64::from(u32::MAX)
    }

    fn random_below(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            0
        } else {
            (self.next_random_u32() as usize) % bound
        }
    }

    fn physical(&self, key: usize) -> bool {
        if key < 64 {
            self.physical_low & (1u64 << key) != 0
        } else if key < 128 {
            self.physical_high & (1u64 << (key - 64)) != 0
        } else {
            false
        }
    }

    fn set_physical(&mut self, key: usize, down: bool) {
        if key >= 128 {
            return;
        }
        let was_down = self.physical(key);
        if was_down == down {
            return;
        }
        if key < 64 {
            if down {
                self.physical_low |= 1u64 << key;
            } else {
                self.physical_low &= !(1u64 << key);
            }
        } else if down {
            self.physical_high |= 1u64 << (key - 64);
        } else {
            self.physical_high &= !(1u64 << (key - 64));
        }
        if down {
            self.physical_count += 1;
        } else {
            self.physical_count = self.physical_count.saturating_sub(1);
        }
    }

    fn current_seq_key(&self, params: &ArpParams) -> ArpSeqKey {
        ArpSeqKey {
            chord_version: self.chord_version,
            note_order: params.note_order as u8,
            octave_order: params.octave_order as u8,
            octaves: params.octaves as u8,
            octaves_random: params.octaves_random as u8,
            velocity_mode: params.velocity_mode as u8,
            velocity_fixed: params.velocity_fixed,
        }
    }

    fn build_octave_order(
        &mut self,
        mode: usize,
        octaves: usize,
        out: &mut [u8; ARP_MAX_OCTAVES * 2],
    ) -> usize {
        let o = octaves.clamp(1, ARP_MAX_OCTAVES);
        if o == 1 {
            out[0] = 0;
            return 1;
        }
        let mut len = 0usize;
        let mut push = |value: usize| {
            if len < out.len() {
                out[len] = value as u8;
                len += 1;
            }
        };
        match mode {
            0 => {
                for value in 0..o {
                    push(value);
                }
            }
            1 => {
                for value in (0..o).rev() {
                    push(value);
                }
            }
            2 => {
                for value in 0..o {
                    push(value);
                }
                for value in (1..o - 1).rev() {
                    push(value);
                }
            }
            3 => {
                for value in 0..o {
                    push(value);
                }
                for value in (0..o).rev() {
                    push(value);
                }
            }
            4 => {
                for value in (0..o).rev() {
                    push(value);
                }
                for value in 1..o - 1 {
                    push(value);
                }
            }
            5 => {
                for value in (0..o).rev() {
                    push(value);
                }
                for value in 0..o {
                    push(value);
                }
            }
            _ => {
                // Random and Random Once: the caller decides whether a cycle reuses the old
                // sequence or builds a fresh one (which redraws this permutation).
                let mut perm = [0u8; ARP_MAX_OCTAVES];
                for (index, slot) in perm.iter_mut().enumerate().take(o) {
                    *slot = index as u8;
                }
                for index in (1..o).rev() {
                    let swap = self.random_below(index + 1);
                    perm.swap(index, swap);
                }
                for value in perm.iter().take(o) {
                    push(usize::from(*value));
                }
            }
        }
        len
    }

    fn build_sequence(&mut self, params: &ArpParams) {
        let n = self.chord_len.min(ARP_MAX_CHORD);
        let key = self.current_seq_key(params);
        self.sequence_len = 0;
        self.sequence_key = Some(key);
        if n == 0 {
            return;
        }
        let chord = self.chord;
        let octaves = if params.octaves_random > 0 {
            (params.octaves + self.random_below(params.octaves_random + 1))
                .clamp(1, ARP_MAX_OCTAVES)
        } else {
            params.octaves.clamp(1, ARP_MAX_OCTAVES)
        };


        let mode_velocity = match params.velocity_mode {
            1 => chord[0].velocity,
            2 => chord[n - 1].velocity,
            3 => chord[..n]
                .iter()
                .map(|note| note.velocity)
                .fold(0.0f32, f32::max),
            4 => chord[..n]
                .iter()
                .map(|note| note.velocity)
                .fold(1.0f32, f32::min),
            5 => {
                let sum: f32 = chord[..n].iter().map(|note| note.velocity).sum();
                sum / n as f32
            }
            6 => f32::from(params.velocity_fixed) / 127.0,
            _ => 0.0,
        };
        let mut sorted = [0usize; ARP_MAX_CHORD];
        for (index, slot) in sorted.iter_mut().enumerate().take(n) {
            *slot = index;
        }
        // Insertion sort by MIDI key (the chord is tiny and this never allocates).
        for index in 1..n {
            let mut cursor = index;
            while cursor > 0 && chord[sorted[cursor - 1]].key > chord[sorted[cursor]].key {
                sorted.swap(cursor - 1, cursor);
                cursor -= 1;
            }
        }

        let mut oct_seq = [0u8; ARP_MAX_OCTAVES * 2];
        let oct_len = self.build_octave_order(params.octave_order, octaves, &mut oct_seq);
        let mut seq = [ArpSeqNote::default(); ARP_MAX_SEQUENCE];
        let mut len = 0usize;
        macro_rules! push_note {
            ($chord_index:expr, $octave:expr) => {{
                let chord_index = $chord_index;
                let midi_key = i32::from(chord[chord_index].key) + 12 * i32::from($octave);
                if midi_key <= 127 && len < ARP_MAX_SEQUENCE {
                    let velocity = if params.velocity_mode == 0 {
                        chord[chord_index].velocity
                    } else {
                        mode_velocity
                    };
                    seq[len] = ArpSeqNote {
                        key: midi_key as u8,
                        channel: chord[chord_index].channel & 0x0F,
                        velocity: velocity.clamp(0.0, 1.0),
                    };
                    len += 1;
                }
            }};
        }
        macro_rules! push_global {
            ($index:expr) => {{
                let global_index = $index;
                push_note!(sorted[global_index % n], (global_index / n) as u8);
            }};
        }

        let total_global = n * octaves;
        match params.note_order {
            0 => {
                // As Played: played order within each octave, octaves in Octave Order.
                for &octave in oct_seq.iter().take(oct_len) {
                    for chord_index in 0..n {
                        push_note!(chord_index, octave);
                    }
                }
            }
            1 => {
                for &octave in oct_seq.iter().take(oct_len) {
                    for &chord_index in sorted.iter().take(n) {
                        push_note!(chord_index, octave);
                    }
                }
            }
            2 => {
                for &octave in oct_seq.iter().take(oct_len) {
                    for &chord_index in sorted.iter().take(n).rev() {
                        push_note!(chord_index, octave);
                    }
                }
            }
            3 => {
                // Up->Down across all octaves (ignores Octave Order).
                for global in 0..total_global {
                    push_global!(global);
                }
                if total_global > 2 {
                    for global in (1..total_global - 1).rev() {
                        push_global!(global);
                    }
                }
            }
            4 => {
                // Up->Down 2: both endpoints repeated.
                for global in 0..total_global {
                    push_global!(global);
                }
                for global in (0..total_global).rev() {
                    push_global!(global);
                }
            }
            5 => {
                // Up->Down Oct: up then down inside each octave.
                for &octave in oct_seq.iter().take(oct_len) {
                    for &chord_index in sorted.iter().take(n) {
                        push_note!(chord_index, octave);
                    }
                    if n > 2 {
                        for &chord_index in sorted[1..n - 1].iter().rev() {
                            push_note!(chord_index, octave);
                        }
                    }
                }
            }
            6 => {
                // Up-><-Down: alternating lowest, highest, next lowest...
                let mut low = 0i32;
                let mut high = total_global as i32 - 1;
                while low <= high {
                    push_global!(low as usize);
                    if low == high {
                        break;
                    }
                    push_global!(high as usize);
                    low += 1;
                    if low > high {
                        break;
                    }
                    high -= 1;
                }
            }
            7 => {
                // Up-><-Down Oct: alternating lowest/highest inside each octave.
                for &octave in oct_seq.iter().take(oct_len) {
                    let mut low = 0usize;
                    let mut high = n - 1;
                    while low <= high {
                        push_note!(sorted[low], octave);
                        if low == high {
                            break;
                        }
                        push_note!(sorted[high], octave);
                        low += 1;
                        if low > high {
                            break;
                        }
                        high -= 1;
                    }
                }
            }
            8 => {
                // Down->Up across all octaves.
                for global in (0..total_global).rev() {
                    push_global!(global);
                }
                if total_global > 2 {
                    for global in 1..total_global - 1 {
                        push_global!(global);
                    }
                }
            }
            9 => {
                // Down->Up 2: both endpoints repeated.
                for global in (0..total_global).rev() {
                    push_global!(global);
                }
                for global in 0..total_global {
                    push_global!(global);
                }
            }
            10 => {
                // Down->Up Oct: down then up inside each octave.
                for &octave in oct_seq.iter().take(oct_len) {
                    for &chord_index in sorted.iter().take(n).rev() {
                        push_note!(chord_index, octave);
                    }
                    if n > 2 {
                        for &chord_index in sorted[1..n - 1].iter() {
                            push_note!(chord_index, octave);
                        }
                    }
                }
            }
            11 => {
                // Down-><-Up: alternating highest, lowest, next highest...
                let mut high = total_global as i32 - 1;
                let mut low = 0i32;
                while low <= high {
                    push_global!(high as usize);
                    if low == high {
                        break;
                    }
                    push_global!(low as usize);
                    high -= 1;
                    if high < low {
                        break;
                    }
                    low += 1;
                }
            }
            12 => {
                // Down-><-Up Oct: alternating highest/lowest inside each octave.
                for &octave in oct_seq.iter().take(oct_len) {
                    let mut high = n - 1;
                    let mut low = 0usize;
                    while low <= high {
                        push_note!(sorted[high], octave);
                        if low == high {
                            break;
                        }
                        push_note!(sorted[low], octave);
                        if high == 0 {
                            break;
                        }
                        high -= 1;
                        if high < low {
                            break;
                        }
                        low += 1;
                    }
                }
            }
            13 => {
                // Xross: combined up/down cross pattern in an X shape.
                let mut low = 0i32;
                let mut high = total_global as i32 - 1;
                while low <= high {
                    push_global!(low as usize);
                    low += 1;
                    if low > high {
                        break;
                    }
                    push_global!(high as usize);
                    high -= 1;
                    if low > high {
                        break;
                    }
                    push_global!(high as usize);
                    high -= 1;
                    if low > high {
                        break;
                    }
                    push_global!(low as usize);
                    low += 1;
                }
            }
            14 | 15 => {
                // Random / Random Once across all octaves.
                let mut perm = [0u16; ARP_MAX_SEQUENCE];
                for (index, slot) in perm.iter_mut().enumerate().take(total_global) {
                    *slot = index as u16;
                }
                for index in (1..total_global).rev() {
                    let swap = self.random_below(index + 1);
                    perm.swap(index, swap);
                }
                for &entry in perm.iter().take(total_global) {
                    push_global!(usize::from(entry));
                }
            }
            _ => {
                // Random Oct / Random Oct Once: permute the notes inside every octave.
                let mut perm = [0usize; ARP_MAX_CHORD];
                for (index, slot) in perm.iter_mut().enumerate().take(n) {
                    *slot = index;
                }
                for index in (1..n).rev() {
                    let swap = self.random_below(index + 1);
                    perm.swap(index, swap);
                }
                for &octave in oct_seq.iter().take(oct_len) {
                    for &sorted_pos in perm.iter().take(n) {
                        push_note!(sorted[sorted_pos], octave);
                    }
                }
            }
        }
        self.sequence = seq;
        self.sequence_len = len;
    }

    fn rebuild_sequence_now(&mut self, params: &ArpParams) {
        self.build_sequence(params);
        self.sequence_built = true;
        self.cycle_ready = true;
        if self.sequence_len == 0 {
            self.seq_pos = 0;
        } else {
            self.seq_pos %= self.sequence_len;
        }
    }

    fn prepare_next_step(&mut self, params: &ArpParams, timing: &ArpTiming) {
        if !self.running {
            self.next_step_prepared = false;
            return;
        }
        let step_beats = params.step_beats();
        let step_samples = step_beats / timing.beats_per_sample;
        let swing_unit = if self.next_grid_parity {
            (params.swing + self.random_unit() * params.swing_random).clamp(0.0, 1.0) * 0.5
        } else {
            0.0
        };
        let shift = (params.shift + self.random_unit() * params.shift_random).clamp(-0.5, 0.5);
        if self.sync_beats {
            self.next_step_time = self.next_grid_time + (swing_unit + shift) * step_beats;
            self.next_step_swing_shorten_secs = swing_unit * step_beats * 60.0 / timing.tempo;
        } else {
            self.next_step_time = self.next_grid_time + (swing_unit + shift) * step_samples;
            self.next_step_swing_shorten_secs = swing_unit * step_samples / timing.sample_rate;
        }
        self.next_step_prepared = true;
    }

    /// Anchors the step grid at `offset` samples inside the current block and prepares step 0.
    /// The very first step is never scheduled before the chord change that triggered it.
    fn anchor_grid_at_time(
        &mut self,
        params: &ArpParams,
        timing: &ArpTiming,
        offset: f64,
    ) {
        let step_beats = params.step_beats();
        if self.sync_beats {
            let event_beat = timing.block_start_beat + offset * timing.beats_per_sample;
            let grid_steps = (event_beat / step_beats - 1.0e-9).ceil().max(0.0);
            self.next_grid_time = grid_steps * step_beats;
        } else {
            self.next_grid_time = timing.block_clock + offset;
        }
        self.next_grid_parity = false;
        self.prepare_next_step(params, timing);
        if self.sync_beats {
            let event_beat = timing.block_start_beat + offset * timing.beats_per_sample;
            if self.next_step_time < event_beat {
                self.next_step_time = event_beat;
            }
        } else {
            let event_sample = timing.block_clock + offset;
            if self.next_step_time < event_sample {
                self.next_step_time = event_sample;
            }
        }
    }

    fn advance_step(&mut self, params: &ArpParams, timing: &ArpTiming) {
        if self.sync_beats {
            self.next_grid_time += params.step_beats();
        } else {
            self.next_grid_time += timing.step_samples(params);
        }
        self.next_grid_parity = !self.next_grid_parity;
        self.prepare_next_step(params, timing);
    }

    fn earliest_active_end(&self, block_end: f64) -> Option<f64> {
        let mut earliest = f64::INFINITY;
        for slot in &self.active {
            if slot.active && slot.end_time < block_end {
                earliest = earliest.min(slot.end_time);
            }
        }
        earliest.is_finite().then_some(earliest)
    }

    fn release_active_notes(&mut self, output: &mut Vec<MidiEvent>, offset: u32) {
        for slot in &mut self.active {
            if slot.active {
                arp_push_event(output, MidiEvent::note_off(offset, slot.channel, slot.key));
                slot.active = false;
            }
        }
    }

    fn emit_due_note_offs(
        &mut self,
        earliest: f64,
        output: &mut Vec<MidiEvent>,
        offset: u32,
    ) {
        for slot in &mut self.active {
            if slot.active && slot.end_time <= earliest + 1.0e-6 {
                arp_push_event(output, MidiEvent::note_off(offset, slot.channel, slot.key));
                slot.active = false;
            }
        }
    }

    fn stop_sequence(&mut self, output: &mut Vec<MidiEvent>, offset: u32) {
        self.release_active_notes(output, offset);
        self.running = false;
        self.next_step_prepared = false;
        self.seq_pos = 0;
        self.rest_remaining = 0;
        self.cycle_ready = false;
        self.sequence_built = false;
        self.sequence_key = None;
    }

    fn emit_step(
        &mut self,
        timing: &ArpTiming,
        params: &ArpParams,
        offset: u32,
        output: &mut Vec<MidiEvent>,
    ) {
        if !self.running || self.chord_len == 0 {
            return;
        }
        if self.rest_remaining > 0 {
            self.rest_remaining -= 1;
            return;
        }
        if !self.cycle_ready {
            // Cycle start: reuse a deterministic/once pattern when possible, otherwise draw a
            // fresh octave count and/or random permutation.
            let key = self.current_seq_key(params);
            let non_once_random = matches!(params.note_order, 14 | 16) || params.octave_order == 6;
            let reusable = !non_once_random
                && params.octaves_random == 0
                && self.sequence_built
                && self.sequence_key == Some(key);
            if !reusable {
                self.build_sequence(params);
            }
            self.sequence_built = true;
            self.cycle_ready = true;
        }
        if self.sequence_len == 0 {
            return;
        }
        if self.seq_pos >= self.sequence_len {
            self.seq_pos = 0;
        }
        let note = self.sequence[self.seq_pos];
        self.seq_pos += 1;
        if self.seq_pos >= self.sequence_len {
            self.seq_pos = 0;
            self.cycle_ready = false;
            self.rest_remaining = params.rest;
        }
        if params.note_probability < 1.0 {
            let roll = self.random_unit();
            if roll >= params.note_probability {
                return;
            }
        }
        let velocity_scale = (params.velocity_scale
            + self.random_unit() * params.velocity_random)
            .clamp(-1.0, 1.0) as f32;
        let base_velocity = note.velocity.clamp(0.0, 1.0);
        let scaled_velocity = if velocity_scale >= 0.0 {
            base_velocity + (1.0 - base_velocity) * velocity_scale
        } else {
            base_velocity * (1.0 + velocity_scale)
        }
        .clamp(0.0, 1.0);
        if scaled_velocity <= 0.0 {
            // MIDI NoteOn velocity 0 means NoteOff: skip the step instead of emitting a fake
            // note-on with zero velocity.
            return;
        }
        let gate =
            (params.gate + self.random_unit() * params.gate_random).clamp(0.01, 4.0);
        let step_samples = timing.step_samples(params);
        let swing_shorten = self.next_step_swing_shorten_secs * timing.sample_rate;
        let duration = (gate * step_samples - swing_shorten).max(1.0);
        let key = (i32::from(note.key) + params.transpose).clamp(0, 127) as u8;
        let channel = note.channel & 0x0F;

        // Retriggering the same pitch ends the previous note first (no overlapping same-key
        // notes with ambiguous note-offs).
        for slot in &mut self.active {
            if slot.active && slot.channel == channel && slot.key == key {
                arp_push_event(output, MidiEvent::note_off(offset, slot.channel, slot.key));
                slot.active = false;
            }
        }
        let mut free_slot = self.active.iter().position(|slot| !slot.active);
        if free_slot.is_none() {
            // Steal the active note that would have ended first.
            let mut victim = 0usize;
            let mut earliest = f64::INFINITY;
            for (index, slot) in self.active.iter().enumerate() {
                if slot.active && slot.end_time < earliest {
                    earliest = slot.end_time;
                    victim = index;
                }
            }
            let stolen = self.active[victim];
            if stolen.active {
                arp_push_event(output, MidiEvent::note_off(offset, stolen.channel, stolen.key));
            }
            self.active[victim] = ActiveNote::default();
            free_slot = Some(victim);
        }
        if let Some(index) = free_slot {
            let event = MidiEvent::NoteOn {
                offset,
                channel,
                key,
                velocity: scaled_velocity,
                note_id: None,
            };
            if arp_push_event(output, event) {
                self.active[index] = ActiveNote {
                    active: true,
                    channel,
                    key,
                    end_time: timing.block_clock + f64::from(offset) + duration,
                };
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn input_note_on(
        &mut self,
        key: u8,
        channel: u8,
        velocity: f32,
        offset: u32,
        params: &ArpParams,
        timing: &ArpTiming,
        output: &mut Vec<MidiEvent>,
    ) {
        let key = key.min(127);
        let key_index = usize::from(key);
        let was_any_physical = self.physical_count > 0;
        if params.latch && !was_any_physical && self.chord_len > 0 {
            // A new chord gesture while latched replaces the held chord.
            self.chord_len = 0;
            self.chord_version = self.chord_version.wrapping_add(1);
            self.sequence_built = false;
            self.cycle_ready = false;
        }
        self.set_physical(key_index, true);
        let channel = channel & 0x0F;
        let velocity = if velocity.is_finite() {
            velocity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Some(existing) = self.chord[..self.chord_len]
            .iter()
            .position(|note| note.key == key)
        {
            self.chord[existing].velocity = velocity;
            self.chord[existing].channel = channel;
        } else if self.chord_len < ARP_MAX_CHORD {
            self.chord[self.chord_len] = ArpChordNote {
                key,
                channel,
                velocity,
            };
            self.chord_len += 1;
        } else {
            // Chord table is full: the note is tracked physically for latch handling but is not
            // added to the arpeggio.
            return;
        }
        self.chord_version = self.chord_version.wrapping_add(1);
        self.sequence_built = false;

        if !self.running {
            self.running = true;
            self.seq_pos = 0;
            self.rest_remaining = 0;
            self.cycle_ready = false;
            self.sequence_key = None;
            self.anchor_grid_at_time(params, timing, f64::from(offset));
        } else if params.restart {
            self.release_active_notes(output, offset);
            self.seq_pos = 0;
            self.rest_remaining = 0;
            self.cycle_ready = false;
            self.sequence_key = None;
            self.anchor_grid_at_time(params, timing, f64::from(offset));
        } else {
            self.rebuild_sequence_now(params);
        }
    }

    fn input_note_off(
        &mut self,
        key: u8,
        offset: u32,
        params: &ArpParams,
        output: &mut Vec<MidiEvent>,
    ) {
        let key_index = usize::from(key.min(127));
        self.set_physical(key_index, false);
        if params.latch {
            return;
        }
        let Some(existing) = self.chord[..self.chord_len]
            .iter()
            .position(|note| usize::from(note.key) == key_index)
        else {
            return;
        };
        for index in existing..self.chord_len.saturating_sub(1) {
            self.chord[index] = self.chord[index + 1];
        }
        if self.chord_len > 0 {
            self.chord_len -= 1;
        }
        self.chord_version = self.chord_version.wrapping_add(1);
        self.sequence_built = false;
        if self.chord_len == 0 {
            self.stop_sequence(output, offset);
        } else if self.running {
            self.rebuild_sequence_now(params);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_input_event(
        &mut self,
        event: MidiEvent,
        offset: u32,
        params: &ArpParams,
        timing: &ArpTiming,
        output: &mut Vec<MidiEvent>,
    ) {
        match event {
            MidiEvent::NoteOn {
                key,
                channel,
                velocity,
                ..
            } if velocity.is_finite() && velocity > 0.0 => {
                self.input_note_on(key, channel, velocity, offset, params, timing, output);
            }
            MidiEvent::NoteOn { key, .. } | MidiEvent::NoteOff { key, .. } => {
                self.input_note_off(key, offset, params, output);
            }
            other => {
                arp_push_event(output, other.with_offset(offset));
            }
        }
    }
}

#[inline]
fn arp_push_event(output: &mut Vec<MidiEvent>, event: MidiEvent) -> bool {
    if output.len() < MODULE_MIDI_CAPACITY && output.len() < output.capacity() {
        output.push(event);
        true
    } else {
        false
    }
}

impl BuiltinModule for ArpModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Arp
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.rng = ARP_RNG_SEED;
        self.reset_runtime();
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !self.sample_rate.is_finite() || self.sample_rate <= 0.0 {
            return false;
        }
        if context.midi_out.is_empty() {
            return false;
        }
        let params = ArpParams::from_parameters(context.parameters);
        let tempo = if context.transport.tempo.is_finite() && context.transport.tempo > 0.0 {
            context.transport.tempo.clamp(1.0, 999.0)
        } else {
            120.0
        };
        let playing = context.transport.playing;
        let block_start_beat = if context.transport.pos_beats.is_finite() {
            context.transport.pos_beats.max(0.0)
        } else {
            0.0
        };
        let timing = ArpTiming {
            block_clock: self.clock_samples,
            block_start_beat,
            beats_per_sample: tempo / (60.0 * self.sample_rate),
            tempo,
            sample_rate: self.sample_rate,
        };
        let sync_beats = playing && (params.speed - 1.0).abs() < 1.0e-4;
        let input: &[MidiEvent] = context
            .midi_in
            .first()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let output = &mut context.midi_out[0];
        output.clear();

        // Turning Latch off drops latched notes that are no longer physically held.
        if self.prev_latch && !params.latch {
            let mut write = 0usize;
            let mut changed = false;
            for read in 0..self.chord_len {
                let note = self.chord[read];
                if self.physical(usize::from(note.key)) {
                    self.chord[write] = note;
                    write += 1;
                } else {
                    changed = true;
                }
            }
            if changed {
                self.chord_len = write;
                self.chord_version = self.chord_version.wrapping_add(1);
                self.sequence_built = false;
                if self.running {
                    if self.chord_len == 0 {
                        self.stop_sequence(output, 0);
                    } else {
                        self.rebuild_sequence_now(&params);
                    }
                }
            }
        }
        self.prev_latch = params.latch;

        // Transport continuity: detect start and loop/locate jumps.
        let transport_started = playing && !self.prev_playing;
        let mut transport_jumped = false;
        if playing {
            if self.prev_playing {
                let diff = (block_start_beat - self.prev_transport_pos_end).abs();
                if diff > 0.02 {
                    transport_jumped = true;
                }
            }
            self.prev_transport_pos_end = block_start_beat + n as f64 * timing.beats_per_sample;
        } else {
            self.prev_transport_pos_end = 0.0;
        }
        self.prev_playing = playing;

        if self.running {
            if transport_jumped {
                self.release_active_notes(output, 0);
                self.seq_pos = 0;
                self.rest_remaining = 0;
                self.cycle_ready = false;
                self.sync_beats = sync_beats;
                self.anchor_grid_at_time(&params, &timing, 0.0);
            } else if transport_started && sync_beats {
                // A chord held while the transport was stopped resumes on the host grid.
                self.release_active_notes(output, 0);
                self.seq_pos = 0;
                self.rest_remaining = 0;
                self.cycle_ready = false;
                self.sync_beats = true;
                self.anchor_grid_at_time(&params, &timing, 0.0);
            } else if self.sync_beats != sync_beats {
                // Switching between host-synchronised and free-running (Speed moved off 1.0x).
                self.sync_beats = sync_beats;
                self.anchor_grid_at_time(&params, &timing, 0.0);
            }
        } else {
            self.sync_beats = sync_beats;
        }

        // Live parameter edits (order, octaves, velocity mode...) rebuild the running pattern.
        if self.running && self.chord_len > 0 {
            let key = self.current_seq_key(&params);
            if self.sequence_built && self.sequence_key != Some(key) {
                self.rebuild_sequence_now(&params);
            }
            if !self.next_step_prepared {
                self.prepare_next_step(&params, &timing);
            }
        } else if self.running && self.chord_len == 0 {
            self.stop_sequence(output, 0);
        }

        // Merge input events, scheduled note-offs and arp steps in sample-offset order.
        let input_len = input.len();
        let mut input_index = 0usize;
        let max_offset = n.saturating_sub(1) as u32;
        let block_end = timing.block_clock + n as f64;
        loop {
            let step_offset = if self.running && self.next_step_prepared {
                let raw = if self.sync_beats {
                    (self.next_step_time - timing.block_start_beat) / timing.beats_per_sample
                } else {
                    self.next_step_time - timing.block_clock
                };
                if raw < n as f64 - 1.0e-7 {
                    Some(raw.max(0.0))
                } else {
                    None
                }
            } else {
                None
            };
            let input_offset = if input_index < input_len {
                Some(input[input_index].offset().min(max_offset) as f64)
            } else {
                None
            };
            let active_end = self.earliest_active_end(block_end - 1.0e-7);
            let active_offset =
                active_end.map(|end| (end - timing.block_clock).max(0.0));

            let active_time = active_offset.unwrap_or(f64::INFINITY);
            let input_time = input_offset.unwrap_or(f64::INFINITY);
            let step_time = step_offset.unwrap_or(f64::INFINITY);
            if !active_time.is_finite() && !input_time.is_finite() && !step_time.is_finite() {
                break;
            }
            if active_time <= input_time + 1.0e-9 && active_time <= step_time + 1.0e-9 {
                let offset = active_time.round().clamp(0.0, f64::from(max_offset)) as u32;
                if let Some(earliest) = active_end {
                    self.emit_due_note_offs(earliest, output, offset);
                }
            } else if input_time <= step_time + 1.0e-9 {
                let offset = input_offset.unwrap_or(0.0).round().clamp(0.0, f64::from(max_offset)) as u32;
                let event = input[input_index];
                input_index += 1;
                self.handle_input_event(event, offset, &params, &timing, output);
            } else {
                let offset = step_time.round().clamp(0.0, f64::from(max_offset)) as u32;
                self.emit_step(&timing, &params, offset, output);
                if self.running {
                    self.advance_step(&params, &timing);
                } else {
                    self.next_step_prepared = false;
                }
            }
        }

        self.clock_samples += n as f64;
        true
    }

    fn all_notes_off(&mut self) {
        self.reset_runtime();
    }
}

// ---------------------------------------------------------------------------------------------
// Audio Sidechain (audio level follower / envelope detector)
// ---------------------------------------------------------------------------------------------

struct AudioSidechainModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
    envelope: f32,
    rms_power: f32,
}

impl AudioSidechainModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
            envelope: 0.0,
            rms_power: 0.0,
        }
    }

    fn reset_state(&mut self) {
        self.envelope = 0.0;
        self.rms_power = 0.0;
        self.control.set_modulation(0.0);
        self.control.set_phase(0.0);
    }
}

impl BuiltinModule for AudioSidechainModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::AudioSidechain
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.reset_state();
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !self.sample_rate.is_finite() || self.sample_rate <= 0.0 {
            return false;
        }
        let sr = self.sample_rate as f32;
        let parameters = context.parameters;
        let attack = AUDIO_SIDECHAIN_PARAMS[0]
            .normalized_to_plain(param(parameters, 1)) as f32;
        let release = AUDIO_SIDECHAIN_PARAMS[1]
            .normalized_to_plain(param(parameters, 2)) as f32;
        let gain_db = AUDIO_SIDECHAIN_PARAMS[2]
            .normalized_to_plain(param(parameters, 3)) as f32;
        let gain = 10.0f32.powf(gain_db / 20.0);
        let gain = if gain.is_finite() {
            gain.clamp(1.0e-4, 1.0e4)
        } else {
            1.0
        };
        let use_rms = toggle(parameters, 4);
        let attack_coeff = if attack.is_finite() && attack > 0.0 {
            1.0 - (-1.0 / (attack * sr)).exp()
        } else {
            1.0
        };
        let release_coeff = if release.is_finite() && release > 0.0 {
            1.0 - (-1.0 / (release * sr)).exp()
        } else {
            1.0
        };
        // Short 10 ms power average for the RMS detection mode.
        let rms_coeff = 1.0 - (-1.0 / (0.01 * sr)).exp();
        let input_channels = context.inputs.first().map(|bus| bus.channels).unwrap_or(&[]);
        let left = input_channels.first().copied();
        let right = input_channels.get(1).copied();
        let mut envelope = self.envelope;
        let mut rms_power = self.rms_power;
        for sample in 0..n {
            let left_sample = left
                .and_then(|data| data.get(sample))
                .copied()
                .unwrap_or(0.0);
            let right_sample = right
                .and_then(|data| data.get(sample))
                .copied()
                .unwrap_or(0.0);
            let target = if use_rms {
                let left_scaled = left_sample * gain;
                let right_scaled = right_sample * gain;
                let power = 0.5 * (left_scaled * left_scaled + right_scaled * right_scaled);
                rms_power += rms_coeff * (power - rms_power);
                if rms_power.is_finite() && rms_power > 0.0 {
                    rms_power.sqrt().clamp(0.0, 1.0)
                } else {
                    0.0
                }
            } else {
                (left_sample.abs().max(right_sample.abs()) * gain)
                    .clamp(0.0, 1.0)
            };
            let coeff = if target > envelope {
                attack_coeff
            } else {
                release_coeff
            };
            envelope = module_sanitize(envelope + coeff * (target - envelope));
            if envelope < 0.0 || !envelope.is_finite() {
                envelope = 0.0;
            } else if envelope > 1.0 {
                envelope = 1.0;
            }
            rms_power = module_sanitize(rms_power);
            if rms_power < 0.0 || !rms_power.is_finite() {
                rms_power = 0.0;
            } else if rms_power > 16.0 {
                rms_power = 16.0;
            }
        }
        self.envelope = envelope;
        self.rms_power = rms_power;
        let output = module_sanitize(envelope.clamp(0.0, 1.0));
        self.control.set_modulation(output);
        self.control.set_phase(output);
        true
    }

    fn all_notes_off(&mut self) {
        self.reset_state();
    }
}

// ---------------------------------------------------------------------------------------------
// Mid/Side Splitter (stereo L/R -> Mid = L + R and Side = L - R stereo outputs)
// ---------------------------------------------------------------------------------------------

struct MidSideSplitterModule {
    control: Arc<ModuleControl>,
    sample_rate: f64,
}

impl MidSideSplitterModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        Self {
            control,
            sample_rate: 48_000.0,
        }
    }
}

impl BuiltinModule for MidSideSplitterModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::MidSideSplitter
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !self.sample_rate.is_finite() || self.sample_rate <= 0.0 {
            return false;
        }
        if context.outputs.len() < 2 {
            return false;
        }
        let input_channels = context.inputs.first().map(|bus| bus.channels).unwrap_or(&[]);
        let left = input_channels.first().copied();
        let right = input_channels.get(1).copied();
        let (mid_bus, rest) = context.outputs.split_at_mut(1);
        let Some(mid_bus) = mid_bus.first_mut() else {
            return false;
        };
        let Some(side_bus) = rest.first_mut() else {
            return false;
        };
        for sample in 0..n {
            let left_sample = left
                .and_then(|data| data.get(sample))
                .copied()
                .unwrap_or(0.0);
            let right_sample = right
                .and_then(|data| data.get(sample))
                .copied()
                .unwrap_or(0.0);
            let mid = module_sanitize(left_sample + right_sample);
            let side = module_sanitize(left_sample - right_sample);
            for channel in mid_bus.channels.iter_mut() {
                if let Some(slot) = channel.get_mut(sample) {
                    *slot = mid;
                }
            }
            for channel in side_bus.channels.iter_mut() {
                if let Some(slot) = channel.get_mut(sample) {
                    *slot = side;
                }
            }
        }
        true
    }

    fn all_notes_off(&mut self) {}
}

// ---------------------------------------------------------------------------------------------
// Wavetable generator
// ---------------------------------------------------------------------------------------------

const WAVETABLE_MAX_VOICES: usize = 24;
const WAVETABLE_UNISON_MAX: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WavetableAmpStage {
    Attack,
    Decay,
    Sustain,
    Release,
}

/// Per-block VCA envelope configuration computed from the amplitude parameters (no per-sample
/// allocation or locks; analog mode uses precomputed exponential coefficients).
#[derive(Clone, Copy)]
struct WavetableAmpRuntime {
    attack_inc: f32,
    decay_inc: f32,
    sustain: f32,
    release_samples: f32,
    attack_coeff: f32,
    decay_coeff: f32,
    release_coeff: f32,
    velocity_amount: f32,
    gain: f32,
    digital: bool,
}

#[derive(Clone, Copy)]
struct WavetableVoice {
    active: bool,
    stage: WavetableAmpStage,
    release_step: f32,
    key: u8,
    channel: u8,
    velocity: f32,
    envelope: f32,
    age: u64,
    phases: [f32; WAVETABLE_UNISON_MAX],
    phase_seeds: [f32; WAVETABLE_UNISON_MAX],
}

impl WavetableVoice {
    const SILENT: Self = Self {
        active: false,
        stage: WavetableAmpStage::Release,
        release_step: 0.0,
        key: 0,
        channel: 0,
        velocity: 0.0,
        envelope: 0.0,
        age: 0,
        phases: [0.0; WAVETABLE_UNISON_MAX],
        phase_seeds: [0.0; WAVETABLE_UNISON_MAX],
    };
}

struct WavetableModule {
    control: Arc<ModuleControl>,
    table: Arc<Wavetable>,
    voices: [WavetableVoice; WAVETABLE_MAX_VOICES],
    next_age: u64,
    pitch_bend: [f32; 16],
    rng: u64,
}

impl WavetableModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        let key = control.wavetable_path();
        let table = wavetable::resolve_wavetable_path(&key)
            .and_then(|path| wavetable::load_wavetable(&path).ok())
            .unwrap_or_else(Wavetable::fallback_sine);
        let table = Arc::new(table);
        control.set_loaded_wavetable(Arc::clone(&table));
        Self {
            control,
            table,
            voices: [WavetableVoice::SILENT; WAVETABLE_MAX_VOICES],
            next_age: 1,
            pitch_bend: [0.0; 16],
            rng: 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn random_unit(&mut self) -> f32 {
        self.rng = self
            .rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.rng >> 40) as u32) as f32 / (1u32 << 24) as f32
    }

    fn start_note(
        &mut self,
        channel: u8,
        key: u8,
        velocity: f32,
        amp: &WavetableAmpRuntime,
    ) {
        let velocity = if velocity.is_finite() {
            velocity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if velocity <= 0.0 {
            self.release_note(channel, key, amp);
            return;
        }
        let slot = self.voices.iter().position(|voice| !voice.active).unwrap_or_else(|| {
            self.voices
                .iter()
                .enumerate()
                .min_by(|(_, left), (_, right)| {
                    left.age
                        .cmp(&right.age)
                        .then_with(|| left.velocity.total_cmp(&right.velocity))
                })
                .map(|(index, _)| index)
                .unwrap_or(0)
        });
        let mut voice = WavetableVoice {
            active: true,
            stage: WavetableAmpStage::Attack,
            release_step: 0.0,
            key,
            channel: channel & 0x0F,
            velocity,
            envelope: 0.0,
            age: self.next_age,
            phases: [0.0; WAVETABLE_UNISON_MAX],
            phase_seeds: [0.0; WAVETABLE_UNISON_MAX],
        };
        self.next_age = self.next_age.wrapping_add(1);
        for seed in &mut voice.phase_seeds {
            *seed = self.random_unit();
        }
        self.voices[slot] = voice;
    }

    fn release_note(&mut self, channel: u8, key: u8, amp: &WavetableAmpRuntime) {
        let channel = channel & 0x0F;
        for voice in &mut self.voices {
            if voice.active
                && voice.stage != WavetableAmpStage::Release
                && voice.key == key
                && voice.channel == channel
            {
                voice.stage = WavetableAmpStage::Release;
                voice.release_step = voice.envelope / amp.release_samples.max(1.0);
            }
        }
    }

    fn apply_midi_event(&mut self, event: MidiEvent, amp: &WavetableAmpRuntime) {
        match event {
            MidiEvent::NoteOn {
                channel,
                key,
                velocity,
                ..
            } => self.start_note(channel, key, velocity, amp),
            MidiEvent::NoteOff { channel, key, .. } => {
                self.release_note(channel, key, amp);
            }
            MidiEvent::PitchBend { channel, value, .. } => {
                let slot = usize::from(channel & 0x0F);
                let normalized = (f32::from(value.min(16_383)) - 8192.0) / 8192.0;
                self.pitch_bend[slot] = normalized * 2.0;
            }
            MidiEvent::ControlChange {
                controller: 120 | 123,
                ..
            } => self.all_notes_off(),
            _ => {}
        }
    }
}

impl BuiltinModule for WavetableModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Wavetable
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.voices = [WavetableVoice::SILENT; WAVETABLE_MAX_VOICES];
        self.next_age = 1;
        self.pitch_bend = [0.0; 16];
        self.control.set_phase(0.0);
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !context.sample_rate.is_finite()
            || context.sample_rate <= 0.0
            || context.parameters.len() < WAVETABLE_PARAMS.len()
        {
            return false;
        }
        let sample_rate = context.sample_rate as f32;
        let pitch = -24.0 + 48.0 * param(context.parameters, 1);
        let octave = -4.0 + 8.0 * param(context.parameters, 2);
        let level = param(context.parameters, 3);
        let pan = -1.0 + 2.0 * param(context.parameters, 4);
        let wt_position = param(context.parameters, 5);
        let unison = (1.0 + 15.0 * param(context.parameters, 6))
            .round()
            .clamp(1.0, WAVETABLE_UNISON_MAX as f32) as usize;
        let detune = param(context.parameters, 7);
        let phase_offset = param(context.parameters, 8);
        let phase_spread = param(context.parameters, 9);
        let attack_seconds =
            WAVETABLE_PARAMS[9].normalized_to_plain(param(context.parameters, 10)) as f32;
        let decay_seconds =
            WAVETABLE_PARAMS[10].normalized_to_plain(param(context.parameters, 11)) as f32;
        let sustain = param(context.parameters, 12);
        let release_seconds =
            WAVETABLE_PARAMS[12].normalized_to_plain(param(context.parameters, 13)) as f32;
        let velocity_amount = param(context.parameters, 14);
        let gain_db = WAVETABLE_PARAMS[14].normalized_to_plain(param(context.parameters, 15)) as f32;
        let digital = param(context.parameters, 16) >= 0.5;
        let attack_samples = (attack_seconds.max(0.001) * sample_rate).max(1.0);
        let decay_samples = (decay_seconds.max(0.001) * sample_rate).max(1.0);
        let release_samples = (release_seconds.max(0.001) * sample_rate).max(1.0);
        let attack_coeff = if digital {
            0.0
        } else {
            1.0 - (-4.6 / attack_samples).exp()
        };
        let decay_coeff = if digital {
            0.0
        } else {
            1.0 - (-4.6 / decay_samples).exp()
        };
        let release_coeff = if digital {
            0.0
        } else {
            (-6.9 / release_samples).exp()
        };
        let amp_runtime = WavetableAmpRuntime {
            attack_inc: 1.0 / attack_samples,
            decay_inc: (1.0 - sustain).max(0.0) / decay_samples,
            sustain,
            release_samples,
            attack_coeff,
            decay_coeff,
            release_coeff,
            velocity_amount,
            gain: 10.0f32.powf(gain_db / 20.0),
            digital,
        };
        let unison_gain = 0.25 / (unison as f32).sqrt();
        let spread_x = if unison > 1 { 0.5 } else { 0.0 };
        // Unison frequency ratios and pan gains depend only on block-constant parameters:
        // precompute them once instead of calling powf/cos/sin per voice and per sample.
        let mut unison_ratio = [1.0f32; WAVETABLE_UNISON_MAX];
        let mut unison_left = [0.0f32; WAVETABLE_UNISON_MAX];
        let mut unison_right = [0.0f32; WAVETABLE_UNISON_MAX];
        for index in 0..unison {
            let x = if unison > 1 {
                (index as f32 / (unison - 1) as f32) * 2.0 - 1.0
            } else {
                0.0
            };
            unison_ratio[index] = 2.0f32.powf(x * detune / 12.0);
            let oscillator_pan = (pan + x * spread_x).clamp(-1.0, 1.0);
            let angle = (oscillator_pan + 1.0) * std::f32::consts::FRAC_PI_4;
            unison_left[index] = angle.cos();
            unison_right[index] = angle.sin();
        }

        let Some(output_bus) = context.outputs.first_mut() else {
            return true;
        };
        let mut channel_iter = output_bus.channels.iter_mut();
        let Some(left_slice) = channel_iter.next() else {
            return true;
        };
        let right_slice = channel_iter.next();
        let left_len = n.min(left_slice.len());
        let left = &mut left_slice[..left_len];
        let mut right = right_slice.map(|slice| {
            let len = n.min(slice.len());
            &mut slice[..len]
        });

        let events: &[MidiEvent] = context
            .midi_in
            .first()
            .map(|buffer| buffer.as_slice())
            .unwrap_or(&[]);
        let mut event_index = 0usize;
        for sample in 0..n {
            while event_index < events.len() && events[event_index].offset() as usize <= sample {
                let event = events[event_index];
                self.apply_midi_event(event, &amp_runtime);
                event_index += 1;
            }
            let mut out_left = 0.0f32;
            let mut out_right = 0.0f32;
            for voice in &mut self.voices {
                if !voice.active {
                    continue;
                }
                match voice.stage {
                    WavetableAmpStage::Attack => {
                        if amp_runtime.digital {
                            voice.envelope += amp_runtime.attack_inc;
                            if voice.envelope >= 1.0 {
                                voice.envelope = 1.0;
                                voice.stage = WavetableAmpStage::Decay;
                            }
                        } else {
                            voice.envelope +=
                                (1.0 - voice.envelope) * amp_runtime.attack_coeff;
                            if voice.envelope >= 0.998 {
                                voice.envelope = 1.0;
                                voice.stage = WavetableAmpStage::Decay;
                            }
                        }
                    }
                    WavetableAmpStage::Decay => {
                        if amp_runtime.digital {
                            voice.envelope -= amp_runtime.decay_inc;
                            if voice.envelope <= amp_runtime.sustain {
                                voice.envelope = amp_runtime.sustain;
                                voice.stage = WavetableAmpStage::Sustain;
                            }
                        } else {
                            voice.envelope +=
                                (amp_runtime.sustain - voice.envelope) * amp_runtime.decay_coeff;
                            if (voice.envelope - amp_runtime.sustain).abs() <= 0.002 {
                                voice.envelope = amp_runtime.sustain;
                                voice.stage = WavetableAmpStage::Sustain;
                            }
                        }
                    }
                    WavetableAmpStage::Sustain => {
                        voice.envelope = amp_runtime.sustain;
                    }
                    WavetableAmpStage::Release => {
                        if amp_runtime.digital {
                            voice.envelope -= voice.release_step;
                        } else {
                            voice.envelope *= amp_runtime.release_coeff;
                        }
                        if voice.envelope <= 0.0005 {
                            voice.envelope = 0.0;
                            voice.active = false;
                            continue;
                        }
                    }
                }
                let base_semis = i32::from(voice.key) as f32 - 69.0
                    + pitch
                    + octave * 12.0
                    + self.pitch_bend[usize::from(voice.channel & 0x0F)];
                let base_freq = 440.0 * 2.0f32.powf(base_semis / 12.0);
                let velocity_factor = 1.0 - amp_runtime.velocity_amount
                    + amp_runtime.velocity_amount * voice.velocity;
                let gain = voice.envelope
                    * velocity_factor
                    * level
                    * unison_gain
                    * amp_runtime.gain;
                for index in 0..unison {
                    let freq = base_freq * unison_ratio[index];
                    let phase_inc = (freq / sample_rate).clamp(0.0, 0.49);
                    let offset = phase_offset + phase_spread * voice.phase_seeds[index];
                    let read_phase = voice.phases[index] + offset;
                    let table_sample = self.table.sample(read_phase, wt_position);
                    voice.phases[index] = (voice.phases[index] + phase_inc).fract();
                    let amplitude = table_sample * gain;
                    out_left += amplitude * unison_left[index];
                    out_right += amplitude * unison_right[index];
                }
            }
            if let Some(slot) = left.get_mut(sample) {
                *slot = module_sanitize(out_left);
            }
            if let Some(slot) = right.as_deref_mut().and_then(|buffer| buffer.get_mut(sample)) {
                *slot = module_sanitize(out_right);
            }
        }
        let display_phase = self
            .voices
            .iter()
            .find(|voice| voice.active)
            .map(|voice| (voice.phases[0] + phase_offset).rem_euclid(1.0))
            .unwrap_or(0.0);
        self.control.set_phase(display_phase);
        true
    }

    fn all_notes_off(&mut self) {
        self.voices.fill(WavetableVoice::SILENT);
    }
}

// ---------------------------------------------------------------------------------------------
// Shared helpers of sample-based generators
// ---------------------------------------------------------------------------------------------

/// Loads one sample file path off the audio thread; missing/unreadable files become an empty
/// preview sample named `Missing: <file>` so the UI can report it.
fn load_sample_file_name(path: &str) -> Arc<SampleBuffer> {
    let trimmed = path.trim();
    let sample = if trimmed.is_empty() {
        SampleBuffer::empty("")
    } else {
        let file_name = std::path::Path::new(trimmed)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| trimmed.to_string());
        match sample::load_sample_file(std::path::Path::new(trimmed)) {
            Ok(loaded) => loaded,
            Err(_) => SampleBuffer::empty(&format!("Missing: {file_name}")),
        }
    };
    Arc::new(sample)
}

/// Loads the sample referenced by the control block and publishes it for the UI preview.
/// Runs on the loader thread only.
fn load_preview_sample(control: &ModuleControl) -> Arc<SampleBuffer> {
    let sample = load_sample_file_name(&control.sample_path());
    control.set_loaded_sample(Arc::clone(&sample));
    sample
}

/// Loads all 8 Sampler slots and publishes them for the UI previews. Runs on the loader thread only.
fn load_preview_samples(control: &ModuleControl) -> [Arc<SampleBuffer>; SAMPLER_SAMPLE_SLOTS] {
    let paths = control.sample_paths();
    let samples = std::array::from_fn(|index| load_sample_file_name(&paths[index]));
    control.set_loaded_samples(std::array::from_fn(|index| Arc::clone(&samples[index])));
    samples
}

/// Allocates the fixed recording buffer of a sample-based module and registers it for the UI.
/// Runs on the loader thread only.
fn configure_module_recorder(control: &ModuleControl, sample_rate: f64) -> Arc<RecorderBuffer> {
    let recorder = Arc::new(RecorderBuffer::new(sample_rate));
    control.set_recorder(Arc::clone(&recorder));
    recorder
}

/// Audio-thread helper: copies the incoming audio block into the recorder while recording.
fn record_module_input(recorder: &RecorderBuffer, recording: bool, context: &ModuleProcessContext<'_, '_, '_, '_, '_>) {
    if !recording || context.num_samples == 0 {
        return;
    }
    let channels = context.inputs.first().map(|bus| bus.channels).unwrap_or(&[]);
    let left = channels.first().copied();
    let right = channels.get(1).copied();
    recorder.push_block(left, right, context.num_samples);
}

// ---------------------------------------------------------------------------------------------
// Oscillator (monophonic wavetable-based oscillator with glide, pitch bend and FM/PM input)
// ---------------------------------------------------------------------------------------------

const OSCILLATOR_HELD_NOTES: usize = 16;

/// Builds the four single-cycle oscillator waveforms (sine, triangle, saw, square) as a wavetable.
fn oscillator_wavetable() -> Wavetable {
    const SIZE: usize = 2048;
    let mut frames = Vec::with_capacity(SIZE * 4);
    for index in 0..SIZE {
        let phase = index as f32 / SIZE as f32;
        frames.push((std::f32::consts::TAU * phase).sin());
    }
    for index in 0..SIZE {
        let phase = index as f32 / SIZE as f32;
        frames.push(1.0 - 4.0 * (phase - 0.5).abs());
    }
    for index in 0..SIZE {
        let phase = index as f32 / SIZE as f32;
        frames.push(2.0 * phase - 1.0);
    }
    for index in 0..SIZE {
        let phase = index as f32 / SIZE as f32;
        frames.push(if phase < 0.5 { 1.0 } else { -1.0 });
    }
    Wavetable::from_frames(frames, SIZE, 4).unwrap_or_else(Wavetable::fallback_sine)
}

/// Reads one wavetable frame with linear interpolation at `phase` (wrapped to `0..1`).
fn oscillator_lookup(table: &Wavetable, waveform: usize, phase: f32) -> f32 {
    let frame = table.frame(waveform);
    if frame.len() < 2 {
        return 0.0;
    }
    let wrapped = phase - phase.floor();
    let scaled = wrapped * frame.len() as f32;
    let index0 = (scaled.floor() as usize) % frame.len();
    let index1 = (index0 + 1) % frame.len();
    let mix = scaled - scaled.floor();
    frame[index0] + (frame[index1] - frame[index0]) * mix
}

const OSCILLATOR_UNISON_MAX: usize = 16;

struct OscillatorModule {
    control: Arc<ModuleControl>,
    table: Wavetable,
    phases: [f32; OSCILLATOR_UNISON_MAX],
    phase_seeds: [f32; OSCILLATOR_UNISON_MAX],
    rng: u64,
    current_semis: f32,
    target_semis: f32,
    stage: WavetableAmpStage,
    release_step: f32,
    envelope: f32,
    velocity: f32,
    held: [u8; OSCILLATOR_HELD_NOTES],
    held_count: usize,
    pitch_bend: f32,
}

impl OscillatorModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        let mut module = Self {
            control,
            table: oscillator_wavetable(),
            phases: [0.0; OSCILLATOR_UNISON_MAX],
            phase_seeds: [0.0; OSCILLATOR_UNISON_MAX],
            rng: 0x9E37_79B9_7F4A_7C15,
            current_semis: 0.0,
            target_semis: 0.0,
            stage: WavetableAmpStage::Release,
            release_step: 0.0,
            envelope: 0.0,
            velocity: 1.0,
            held: [0; OSCILLATOR_HELD_NOTES],
            held_count: 0,
            pitch_bend: 0.0,
        };
        for index in 0..OSCILLATOR_UNISON_MAX {
            let seed = module.random_unit();
            module.phase_seeds[index] = seed;
        }
        module
    }

    fn random_unit(&mut self) -> f32 {
        self.rng = self
            .rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.rng >> 40) as u32) as f32 / (1u32 << 24) as f32
    }

    fn push_held(&mut self, key: u8) {
        // A duplicate NoteOn for an already-held key must not add a second copy: the matching
        // NoteOff would remove only one and leave the oscillator sounding forever.
        if let Some(index) = self.held[..self.held_count]
            .iter()
            .rposition(|held| *held == key)
        {
            self.held.copy_within(index + 1..self.held_count, index);
            self.held_count -= 1;
        }
        if self.held_count >= OSCILLATOR_HELD_NOTES {
            self.held.copy_within(1.., 0);
            self.held_count = OSCILLATOR_HELD_NOTES - 1;
        }
        self.held[self.held_count] = key;
        self.held_count += 1;
    }

    fn note_on(
        &mut self,
        key: u8,
        velocity: f32,
        pitch: f32,
        gliding: bool,
        amp: &WavetableAmpRuntime,
    ) {
        let was_held = self.held_count > 0;
        self.push_held(key);
        self.target_semis = key as f32 - 69.0 + pitch;
        // Snap to the first note (or when glide is zero or the envelope has finished); glide
        // only between held notes.
        if !gliding
            || !was_held
            || self.stage == WavetableAmpStage::Release
            || self.envelope <= 0.0
        {
            self.current_semis = self.target_semis;
        }
        let velocity = if velocity.is_finite() {
            velocity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if velocity <= 0.0 {
            self.note_off(key, pitch, amp);
            return;
        }
        self.velocity = velocity;
        if !was_held || self.stage == WavetableAmpStage::Release {
            if self.envelope <= 0.0005 {
                self.envelope = 0.0;
            }
            self.stage = WavetableAmpStage::Attack;
            self.release_step = 0.0;
        }
    }

    fn note_off(&mut self, key: u8, pitch: f32, amp: &WavetableAmpRuntime) {
        if let Some(index) = self.held[..self.held_count]
            .iter()
            .rposition(|held| *held == key)
        {
            self.held.copy_within(index + 1..self.held_count, index);
            self.held_count -= 1;
        }
        if self.held_count == 0 {
            if self.stage != WavetableAmpStage::Release {
                self.stage = WavetableAmpStage::Release;
                self.release_step = self.envelope / amp.release_samples.max(1.0);
            }
        } else {
            self.target_semis = self.held[self.held_count - 1] as f32 - 69.0 + pitch;
        }
    }

    fn panic_all_notes_off(&mut self) {
        self.held_count = 0;
        self.stage = WavetableAmpStage::Release;
        self.release_step = 0.0;
        self.envelope = 0.0;
    }
}

impl BuiltinModule for OscillatorModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Oscillator
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.phases = [0.0; OSCILLATOR_UNISON_MAX];
        self.current_semis = 0.0;
        self.target_semis = 0.0;
        self.stage = WavetableAmpStage::Release;
        self.release_step = 0.0;
        self.envelope = 0.0;
        self.velocity = 1.0;
        self.held_count = 0;
        self.pitch_bend = 0.0;
        self.control.set_phase(0.0);
        self.control.set_display_rate(0.0);
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !context.sample_rate.is_finite()
            || context.sample_rate <= 0.0
            || context.parameters.len() < OSCILLATOR_PARAMS.len()
        {
            return false;
        }
        let sample_rate = context.sample_rate as f32;
        let waveform = discrete(context.parameters, 1, 4);
        let pitch = -24.0 + 48.0 * param(context.parameters, 2);
        if self.held_count > 0 {
            // Follow live Pitch changes / modulation on held notes instead of only applying the
            // pitch sampled at the last note event.
            self.target_semis = self.held[self.held_count - 1] as f32 - 69.0 + pitch;
        }
        let glide_requested = param(context.parameters, 3) * 2.0;
        let bend_range = param(context.parameters, 4) * 24.0;
        let fm_depth = param(context.parameters, 5);
        let fm_mode = discrete(context.parameters, 6, 2); // 0 = PM, 1 = FM
        let level = param(context.parameters, 7);
        let pan = -1.0 + 2.0 * param(context.parameters, 8);
        let octave = -4.0 + 8.0 * param(context.parameters, 9);
        let unison = (1.0 + 15.0 * param(context.parameters, 10))
            .round()
            .clamp(1.0, OSCILLATOR_UNISON_MAX as f32) as usize;
        let detune = param(context.parameters, 11);
        let phase_offset = param(context.parameters, 12);
        let phase_spread = param(context.parameters, 13);
        let attack_seconds =
            OSCILLATOR_PARAMS[13].normalized_to_plain(param(context.parameters, 14)) as f32;
        let decay_seconds =
            OSCILLATOR_PARAMS[14].normalized_to_plain(param(context.parameters, 15)) as f32;
        let sustain = param(context.parameters, 16);
        let release_seconds =
            OSCILLATOR_PARAMS[16].normalized_to_plain(param(context.parameters, 17)) as f32;
        let velocity_amount = param(context.parameters, 18);
        let gain_db =
            OSCILLATOR_PARAMS[18].normalized_to_plain(param(context.parameters, 19)) as f32;
        let digital = param(context.parameters, 20) >= 0.5;
        let attack_samples = (attack_seconds.max(0.001) * sample_rate).max(1.0);
        let decay_samples = (decay_seconds.max(0.001) * sample_rate).max(1.0);
        let release_samples = (release_seconds.max(0.001) * sample_rate).max(1.0);
        let attack_coeff = if digital {
            0.0
        } else {
            1.0 - (-4.6 / attack_samples).exp()
        };
        let decay_coeff = if digital {
            0.0
        } else {
            1.0 - (-4.6 / decay_samples).exp()
        };
        let release_coeff = if digital {
            0.0
        } else {
            (-6.9 / release_samples).exp()
        };
        let amp_runtime = WavetableAmpRuntime {
            attack_inc: 1.0 / attack_samples,
            decay_inc: (1.0 - sustain).max(0.0) / decay_samples,
            sustain,
            release_samples,
            attack_coeff,
            decay_coeff,
            release_coeff,
            velocity_amount,
            gain: 10.0f32.powf(gain_db / 20.0),
            digital,
        };
        let unison_gain = 1.0 / (unison as f32).sqrt();
        let spread_x = if unison > 1 { 0.5 } else { 0.0 };
        let glide_coeff = if glide_requested > 0.0001 {
            1.0 - (-1.0 / (glide_requested * sample_rate)).exp()
        } else {
            0.0
        };
        // Unison frequency ratios and pan gains depend only on block-constant parameters:
        // precompute them once instead of calling powf/cos/sin per unison voice and per sample.
        let mut unison_ratio = [1.0f32; OSCILLATOR_UNISON_MAX];
        let mut unison_left = [0.0f32; OSCILLATOR_UNISON_MAX];
        let mut unison_right = [0.0f32; OSCILLATOR_UNISON_MAX];
        for index in 0..unison {
            let x = if unison > 1 {
                (index as f32 / (unison - 1) as f32) * 2.0 - 1.0
            } else {
                0.0
            };
            unison_ratio[index] = 2.0f32.powf(x * detune / 12.0);
            let oscillator_pan = (pan + x * spread_x).clamp(-1.0, 1.0);
            let angle = (oscillator_pan + 1.0) * std::f32::consts::FRAC_PI_4;
            unison_left[index] = angle.cos();
            unison_right[index] = angle.sin();
        }

        let Some(output_bus) = context.outputs.first_mut() else {
            return true;
        };
        let mut channel_iter = output_bus.channels.iter_mut();
        let Some(left_slice) = channel_iter.next() else {
            return true;
        };
        let right_slice = channel_iter.next();
        let left_len = n.min(left_slice.len());
        let left = &mut left_slice[..left_len];
        let mut right = right_slice.map(|slice| {
            let len = n.min(slice.len());
            &mut slice[..len]
        });
        let input_channels = context.inputs.first().map(|bus| bus.channels).unwrap_or(&[]);
        let mod_left = input_channels.first().copied();
        let mod_right = input_channels.get(1).copied();
        let events: &[MidiEvent] = context
            .midi_in
            .first()
            .map(|buffer| buffer.as_slice())
            .unwrap_or(&[]);
        let mut event_index = 0usize;
        let mut last_phase = self.phases[0];
        let mut last_frequency = 440.0f32 * 2.0f32.powf(self.current_semis / 12.0);
        let mut cached_semis = f32::NAN;
        let mut cached_base_freq = 440.0f32;
        for sample in 0..n {
            while event_index < events.len() && events[event_index].offset() as usize <= sample {
                match events[event_index] {
                    MidiEvent::NoteOn {
                        key, velocity, ..
                    } if velocity > 0.0 => {
                        self.note_on(
                            key,
                            velocity,
                            pitch,
                            glide_requested > 0.0001,
                            &amp_runtime,
                        );
                    }
                    MidiEvent::NoteOn { key, .. } | MidiEvent::NoteOff { key, .. } => {
                        self.note_off(key, pitch, &amp_runtime);
                    }
                    MidiEvent::PitchBend { value, .. } => {
                        self.pitch_bend =
                            ((f32::from(value.min(16_383)) - 8192.0) / 8192.0).clamp(-1.0, 1.0);
                    }
                    MidiEvent::ControlChange {
                        controller: 120 | 123,
                        ..
                    } => self.panic_all_notes_off(),
                    _ => {}
                }
                event_index += 1;
            }
            if glide_coeff > 0.0 {
                self.current_semis += (self.target_semis - self.current_semis) * glide_coeff;
            } else {
                self.current_semis = self.target_semis;
            }
            match self.stage {
                WavetableAmpStage::Attack => {
                    if amp_runtime.digital {
                        self.envelope += amp_runtime.attack_inc;
                        if self.envelope >= 1.0 {
                            self.envelope = 1.0;
                            self.stage = WavetableAmpStage::Decay;
                        }
                    } else {
                        self.envelope += (1.0 - self.envelope) * amp_runtime.attack_coeff;
                        if self.envelope >= 0.998 {
                            self.envelope = 1.0;
                            self.stage = WavetableAmpStage::Decay;
                        }
                    }
                }
                WavetableAmpStage::Decay => {
                    if amp_runtime.digital {
                        self.envelope -= amp_runtime.decay_inc;
                        if self.envelope <= amp_runtime.sustain {
                            self.envelope = amp_runtime.sustain;
                            self.stage = WavetableAmpStage::Sustain;
                        }
                    } else {
                        self.envelope +=
                            (amp_runtime.sustain - self.envelope) * amp_runtime.decay_coeff;
                        if (self.envelope - amp_runtime.sustain).abs() <= 0.002 {
                            self.envelope = amp_runtime.sustain;
                            self.stage = WavetableAmpStage::Sustain;
                        }
                    }
                }
                WavetableAmpStage::Sustain => {
                    self.envelope = amp_runtime.sustain;
                }
                WavetableAmpStage::Release => {
                    if amp_runtime.digital {
                        self.envelope -= self.release_step;
                    } else {
                        self.envelope *= amp_runtime.release_coeff;
                    }
                    if self.envelope <= 0.0005 {
                        self.envelope = 0.0;
                    }
                }
            }
            let semis = self.current_semis + self.pitch_bend * bend_range + octave * 12.0;
            let modulator = match (mod_left, mod_right) {
                (Some(l), Some(r)) => {
                    (l.get(sample).copied().unwrap_or(0.0)
                        + r.get(sample).copied().unwrap_or(0.0))
                        * 0.5
                }
                (Some(l), None) => l.get(sample).copied().unwrap_or(0.0),
                (None, Some(r)) => r.get(sample).copied().unwrap_or(0.0),
                (None, None) => 0.0,
            };
            let velocity_factor =
                1.0 - velocity_amount + velocity_amount * self.velocity.clamp(0.0, 1.0);
            let gain = self.envelope * velocity_factor * level * unison_gain * amp_runtime.gain;
            let base_freq = if !cached_semis.is_finite() || (semis - cached_semis).abs() > 1e-6 {
                cached_semis = semis;
                cached_base_freq = 440.0 * 2.0f32.powf(semis / 12.0);
                cached_base_freq
            } else {
                cached_base_freq
            };
            let fm_ratio = 1.0 + modulator * fm_depth * 4.0;
            let pm_offset = if fm_mode == 0 {
                modulator * fm_depth * 2.0
            } else {
                0.0
            };
            let mut out_left = 0.0f32;
            let mut out_right = 0.0f32;
            for index in 0..unison {
                let voice_freq = base_freq * unison_ratio[index];
                let frequency = if fm_mode == 1 {
                    (voice_freq * fm_ratio).max(0.0)
                } else {
                    voice_freq
                };
                let offset = phase_offset + phase_spread * self.phase_seeds[index];
                let read_phase = self.phases[index] + offset + pm_offset;
                let value = oscillator_lookup(&self.table, waveform, read_phase);
                self.phases[index] =
                    (self.phases[index] + (frequency / sample_rate).clamp(0.0, 0.49)).fract();
                if index == 0 {
                    last_frequency = frequency;
                }
                let amplitude = value * gain;
                out_left += amplitude * unison_left[index];
                out_right += amplitude * unison_right[index];
            }
            last_phase = (self.phases[0] + phase_offset).rem_euclid(1.0);
            if let Some(slot) = left.get_mut(sample) {
                *slot = module_sanitize(out_left);
            }
            if let Some(slot) = right
                .as_deref_mut()
                .and_then(|buffer| buffer.get_mut(sample))
            {
                *slot = module_sanitize(out_right);
            }
        }
        self.control.set_phase(last_phase);
        self.control.set_display_rate(last_frequency);
        true
    }

    fn all_notes_off(&mut self) {
        self.held_count = 0;
        self.stage = WavetableAmpStage::Release;
        self.release_step = 0.0;
        self.envelope = 0.0;
    }
}

// ---------------------------------------------------------------------------------------------
// FM Synth (polyphonic 4-operator FM synthesizer)
// ---------------------------------------------------------------------------------------------

const FM_MAX_VOICES: usize = 16;

/// Sums a list of `(harmonic, amplitude)` sine partials at `phase` (cycles).
fn fm_harmonic_sum(phase: f32, harmonics: &[(u32, f32)]) -> f32 {
    harmonics
        .iter()
        .map(|&(harmonic, amplitude)| {
            (std::f32::consts::TAU * harmonic as f32 * phase).sin() * amplitude
        })
        .sum()
}

/// Raw (pre-normalization) sample of operator waveform `index` at `phase` (cycles).
fn fm_operator_waveform_raw(index: usize, phase: f32) -> f32 {
    let p = phase.rem_euclid(1.0);
    let tau = std::f32::consts::TAU;
    let fundamental = (tau * p).sin();
    match index {
        // Sine
        0 => fundamental,
        // Parabol: bipolar parabola, -1 at the edges and +1 at the center.
        1 => 1.0 - 8.0 * (p - 0.5) * (p - 0.5),
        // Triangle
        2 => 1.0 - 4.0 * (p - 0.5).abs(),
        // Square
        3 => {
            if p < 0.5 {
                1.0
            } else {
                -1.0
            }
        }
        // Sawtooth
        4 => 2.0 * p - 1.0,
        // Soft Square: rounded square.
        5 => (3.0 * fundamental).tanh() / 3.0f32.tanh(),
        // Soft Tristate: smoothed three-level waveform (+1, 0, -1, 0).
        6 => {
            if p < 1.0 / 3.0 {
                1.0
            } else if p < 0.5 {
                0.0
            } else if p < 5.0 / 6.0 {
                -1.0
            } else {
                0.0
            }
        }
        // Short Tristate: same three-level shape with shorter pulses.
        7 => {
            if p < 0.125 {
                1.0
            } else if p < 0.5 {
                0.0
            } else if p < 0.625 {
                -1.0
            } else {
                0.0
            }
        }
        // PWM Ramp Mod: sawtooth whose phase is modulated by the fundamental.
        8 => {
            let shifted = (p + 0.18 * fundamental).rem_euclid(1.0);
            2.0 * shifted - 1.0
        }
        // 1+3+5 Square: odd harmonics 1, 3 and 5.
        9 => fm_harmonic_sum(p, &[(1, 1.0), (3, 1.0 / 3.0), (5, 1.0 / 5.0)]),
        // 1+2+3 Saw: first three saw harmonics.
        10 => fm_harmonic_sum(p, &[(1, 1.0), (2, 1.0 / 2.0), (3, 1.0 / 3.0)]),
        // 1+2 .. 1+8: fundamental plus one upper harmonic.
        11..=17 => {
            let harmonic = (index - 9) as u32;
            fm_harmonic_sum(p, &[(1, 1.0), (harmonic, 0.5)])
        }
        // 2nd .. 10th Formant: a three-partial bell around the formant harmonic.
        18..=24 => {
            const FORMANT_HARMONICS: [u32; 7] = [2, 3, 4, 5, 6, 8, 10];
            let formant = FORMANT_HARMONICS[index - 18];
            fm_harmonic_sum(
                p,
                &[
                    (formant - 1, 0.35),
                    (formant, 1.0),
                    (formant + 1, 0.35),
                ],
            )
        }
        // TX Wave 2 .. 8: richer fixed harmonic recipes.
        25..=31 => {
            const TX_HARMONICS: [&[(u32, f32)]; 7] = [
                &[(1, 1.0), (2, 0.5), (3, 0.25)],
                &[(1, 1.0), (3, 0.5), (5, 0.25)],
                &[(1, 1.0), (2, 0.5), (4, 0.25)],
                &[(1, 1.0), (3, 0.5), (4, 0.25)],
                &[(1, 1.0), (2, 0.5), (3, 0.33), (4, 0.25)],
                &[(1, 1.0), (2, 0.6), (3, 0.4), (4, 0.3), (5, 0.2)],
                &[(1, 1.0), (3, 0.6), (5, 0.4), (7, 0.3)],
            ];
            fm_harmonic_sum(p, TX_HARMONICS[index - 25])
        }
        _ => fundamental,
    }
}

/// Circularly smooths one waveform frame with two Hann-window passes (loader thread only).
fn fm_smooth_waveform(samples: &mut [f32]) {
    let len = samples.len();
    if len < 4 {
        return;
    }
    let window = (len / 64).max(4).min(len);
    let mut smoothed = vec![0.0f32; len];
    for _ in 0..2 {
        for (index, slot) in smoothed.iter_mut().enumerate() {
            let mut sum = 0.0f32;
            let mut weight_sum = 0.0f32;
            for offset in 0..window {
                let weight = 0.5
                    - 0.5
                        * (std::f32::consts::TAU * offset as f32 / (window - 1) as f32).cos();
                let source = (index + offset + len - window / 2) % len;
                sum += samples[source] * weight;
                weight_sum += weight;
            }
            *slot = sum / weight_sum.max(1e-6);
        }
        samples.copy_from_slice(&smoothed);
    }
}

/// Precomputes all operator waveforms as normalized, zero-mean wavetable frames. Runs on the
/// loader thread when the module is created, never on the audio thread.
fn build_fm_operator_waveforms() -> Vec<f32> {
    let mut table = vec![0.0f32; FM_WAVEFORM_COUNT * FM_WAVEFORM_SIZE];
    for waveform in 0..FM_WAVEFORM_COUNT {
        let start = waveform * FM_WAVEFORM_SIZE;
        let frame = &mut table[start..start + FM_WAVEFORM_SIZE];
        for (index, sample) in frame.iter_mut().enumerate() {
            let phase = index as f32 / FM_WAVEFORM_SIZE as f32;
            *sample = fm_operator_waveform_raw(waveform, phase);
        }
        if matches!(waveform, 6 | 7) {
            fm_smooth_waveform(frame);
        }
        let mean = frame.iter().copied().sum::<f32>() / FM_WAVEFORM_SIZE as f32;
        for sample in frame.iter_mut() {
            *sample -= mean;
        }
        let peak = frame
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        if peak > 1e-6 {
            let scale = 1.0 / peak;
            for sample in frame.iter_mut() {
                *sample *= scale;
            }
        }
    }
    table
}

/// Shared precomputed operator waveform table (normalized, zero-mean frames).
static FM_OPERATOR_WAVEFORM_TABLE: OnceLock<Vec<f32>> = OnceLock::new();

/// Returns the shared precomputed operator waveform table (built once off the audio thread).
pub fn fm_operator_waveform_table() -> &'static [f32] {
    FM_OPERATOR_WAVEFORM_TABLE.get_or_init(build_fm_operator_waveforms)
}

/// One normalized waveform sample for UI previews; `phase` is in cycles.
pub fn fm_operator_waveform_sample(waveform: usize, phase: f32) -> f32 {
    fm_waveform_lookup(fm_operator_waveform_table(), waveform, phase)
}

/// Reads one operator waveform with linear interpolation; `phase` is in cycles (wrapped).
#[inline]
fn fm_waveform_lookup(table: &[f32], waveform: usize, phase: f32) -> f32 {
    let base = waveform.min(FM_WAVEFORM_COUNT - 1) * FM_WAVEFORM_SIZE;
    let wrapped = phase - phase.floor();
    let scaled = wrapped * FM_WAVEFORM_SIZE as f32;
    let floor = scaled.floor();
    let index0 = (floor as usize) % FM_WAVEFORM_SIZE;
    let index1 = (index0 + 1) % FM_WAVEFORM_SIZE;
    let mix = scaled - floor;
    let a = table[base + index0];
    let b = table[base + index1];
    a + (b - a) * mix
}

/// Per-block operator configuration computed from the FM Synth parameters (no allocation or
/// locks on the audio thread).
#[derive(Clone, Copy)]
struct FmOpRuntime {
    /// Frequency multiplier relative to the played note (ratio * fine tune).
    freq_ratio: f32,
    /// Selected waveform index (`0..FM_WAVEFORM_COUNT`) used in Analog mode.
    waveform: usize,
    /// True when the operator reads its wavetable instead of the Analog waveform table.
    use_wavetable: bool,
    /// Wavetable frame position (`0..=1`) used in Wavetable mode.
    wt_position: f32,
    /// Whether the operator is active (disabled operators output and modulate nothing).
    enabled: bool,
    /// Operator output / modulation depth (`0..=1`).
    level: f32,
    attack_inc: f32,
    decay_inc: f32,
    sustain: f32,
    release_samples: f32,
    attack_coeff: f32,
    decay_coeff: f32,
    release_coeff: f32,
}

#[derive(Clone, Copy)]
struct FmSynthVoice {
    active: bool,
    key: u8,
    channel: u8,
    velocity: f32,
    age: u64,
    phases: [f32; FM_OPERATOR_COUNT],
    stages: [WavetableAmpStage; FM_OPERATOR_COUNT],
    envelopes: [f32; FM_OPERATOR_COUNT],
    release_steps: [f32; FM_OPERATOR_COUNT],
    /// Global amplitude/VCA envelope of the voice.
    amp_stage: WavetableAmpStage,
    amp_envelope: f32,
    amp_release_step: f32,
    /// Previous output of operator 4 used by its self-feedback loop.
    feedback_state: f32,
}

impl FmSynthVoice {
    const SILENT: Self = Self {
        active: false,
        key: 0,
        channel: 0,
        velocity: 0.0,
        age: 0,
        phases: [0.0; FM_OPERATOR_COUNT],
        stages: [WavetableAmpStage::Release; FM_OPERATOR_COUNT],
        envelopes: [0.0; FM_OPERATOR_COUNT],
        release_steps: [0.0; FM_OPERATOR_COUNT],
        amp_stage: WavetableAmpStage::Release,
        amp_envelope: 0.0,
        amp_release_step: 0.0,
        feedback_state: 0.0,
    };
}

struct FmSynthModule {
    control: Arc<ModuleControl>,
    /// Shared precomputed, normalized operator waveform frames (read-only on the audio thread).
    waveforms: &'static [f32],
    sample_rate: f64,
    voices: [FmSynthVoice; FM_MAX_VOICES],
    next_age: u64,
    pitch_bend: [f32; 16],
}

impl FmSynthModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        // Loader thread: loads the operator wavetables only when their keys differ from the
        // active bank, so unrelated graph rebuilds do not re-read the same files.
        control.ensure_fm_wavetables_loaded();
        Self {
            control,
            waveforms: fm_operator_waveform_table(),
            sample_rate: 48_000.0,
            voices: [FmSynthVoice::SILENT; FM_MAX_VOICES],
            next_age: 1,
            pitch_bend: [0.0; 16],
        }
    }

    fn start_note(
        &mut self,
        channel: u8,
        key: u8,
        velocity: f32,
        runtime: &[FmOpRuntime; FM_OPERATOR_COUNT],
        amp: &WavetableAmpRuntime,
    ) {
        let velocity = if velocity.is_finite() {
            velocity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if velocity <= 0.0 {
            self.release_note(channel, key, runtime, amp);
            return;
        }
        let slot = self.voices.iter().position(|voice| !voice.active).unwrap_or_else(|| {
            self.voices
                .iter()
                .enumerate()
                .min_by(|(_, left), (_, right)| {
                    left.age
                        .cmp(&right.age)
                        .then_with(|| left.velocity.total_cmp(&right.velocity))
                })
                .map(|(index, _)| index)
                .unwrap_or(0)
        });
        self.voices[slot] = FmSynthVoice {
            active: true,
            key,
            channel: channel & 0x0F,
            velocity,
            age: self.next_age,
            phases: [0.0; FM_OPERATOR_COUNT],
            stages: [WavetableAmpStage::Attack; FM_OPERATOR_COUNT],
            envelopes: [0.0; FM_OPERATOR_COUNT],
            release_steps: [0.0; FM_OPERATOR_COUNT],
            amp_stage: WavetableAmpStage::Attack,
            amp_envelope: 0.0,
            amp_release_step: 0.0,
            feedback_state: 0.0,
        };
        self.next_age = self.next_age.wrapping_add(1);
    }

    fn release_note(
        &mut self,
        channel: u8,
        key: u8,
        runtime: &[FmOpRuntime; FM_OPERATOR_COUNT],
        amp: &WavetableAmpRuntime,
    ) {
        let channel = channel & 0x0F;
        for voice in &mut self.voices {
            if voice.active && voice.key == key && voice.channel == channel {
                for op in 0..FM_OPERATOR_COUNT {
                    if voice.stages[op] != WavetableAmpStage::Release {
                        voice.stages[op] = WavetableAmpStage::Release;
                        voice.release_steps[op] =
                            voice.envelopes[op] / runtime[op].release_samples.max(1.0);
                    }
                }
                if voice.amp_stage != WavetableAmpStage::Release {
                    voice.amp_stage = WavetableAmpStage::Release;
                    voice.amp_release_step =
                        voice.amp_envelope / amp.release_samples.max(1.0);
                }
            }
        }
    }

    fn apply_midi_event(
        &mut self,
        event: MidiEvent,
        runtime: &[FmOpRuntime; FM_OPERATOR_COUNT],
        amp: &WavetableAmpRuntime,
    ) {
        match event {
            MidiEvent::NoteOn {
                channel,
                key,
                velocity,
                ..
            } => self.start_note(channel, key, velocity, runtime, amp),
            MidiEvent::NoteOff { channel, key, .. } => {
                self.release_note(channel, key, runtime, amp);
            }
            MidiEvent::PitchBend { channel, value, .. } => {
                let slot = usize::from(channel & 0x0F);
                let normalized = (f32::from(value.min(16_383)) - 8192.0) / 8192.0;
                self.pitch_bend[slot] = normalized;
            }
            MidiEvent::ControlChange {
                controller: 120 | 123,
                ..
            } => self.all_notes_off(),
            _ => {}
        }
    }
}

impl BuiltinModule for FmSynthModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::FmSynth
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.voices = [FmSynthVoice::SILENT; FM_MAX_VOICES];
        self.next_age = 1;
        self.pitch_bend = [0.0; 16];
        self.control.set_phase(0.0);
        self.control.set_display_rate(0.0);
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !context.sample_rate.is_finite()
            || context.sample_rate <= 0.0
            || context.parameters.len() < FM_SYNTH_PARAMS.len()
        {
            return false;
        }
        let bank_pointer = self.control.fm_wavetable_bank.load(Ordering::Acquire);
        if bank_pointer.is_null() {
            return false;
        }
        // SAFETY: the loader keeps every published bank alive in `fm_wavetable_store`
        // (active or retired) and only drops a retired bank whose generation is lower than
        // `fm_wavetable_in_use`. New banks always have a higher generation, so the bank read
        // here cannot be freed before it is recorded below; it then stays alive because its
        // own generation is never lower than the recorded in-use generation during this block.
        let wavetable_bank = unsafe { &*bank_pointer };
        self.control
            .fm_wavetable_in_use
            .store(wavetable_bank.generation, Ordering::Release);
        let sample_rate = context.sample_rate as f32;
        let algorithm_index =
            discrete(context.parameters, FM_PARAM_ALGORITHM, FM_ALGORITHM_COUNT);
        // Preset topology or user-defined custom routing (modulator target masks).
        let (targets, carriers, order) = if algorithm_index < FM_PRESET_ALGORITHM_COUNT {
            let algorithm = &FM_ALGORITHMS[algorithm_index];
            let mut targets = [0u8; FM_OPERATOR_COUNT];
            for &(from, to) in algorithm.edges {
                targets[from as usize] |= 1u8 << to;
            }
            (targets, algorithm.carriers, algorithm.order)
        } else {
            let mut targets = [0u8; FM_OPERATOR_COUNT];
            for (op, target) in targets.iter_mut().enumerate() {
                *target = (discrete(
                    context.parameters,
                    fm_operator_edges_id(op),
                    16,
                ) as u8)
                    & 0x0F
                    & !(1u8 << op);
            }
            let (targets, order) = match fm_custom_order(targets) {
                Some(order) => (targets, order),
                // Corrupted/cyclic custom routing falls back to no modulation edges.
                None => ([0u8; FM_OPERATOR_COUNT], [0, 1, 2, 3]),
            };
            let mut carriers = 0u8;
            for op in 0..FM_OPERATOR_COUNT {
                if param(context.parameters, fm_operator_out_id(op)) >= 0.5 {
                    carriers |= 1u8 << op;
                }
            }
            (targets, carriers, order)
        };
        let mut enabled_mask = 0u8;
        for op in 0..FM_OPERATOR_COUNT {
            if param(context.parameters, fm_operator_enable_id(op)) >= 0.5 {
                enabled_mask |= 1u8 << op;
            }
        }
        // Keep multi-carrier algorithms at a comparable loudness without clipping.
        let active_carriers = (carriers & enabled_mask).count_ones().max(1);
        let carrier_scale = 1.0 / (active_carriers as f32).sqrt();
        let pitch = -24.0 + 48.0 * param(context.parameters, FM_PARAM_PITCH);
        let octave = -4.0 + 8.0 * param(context.parameters, FM_PARAM_OCTAVE);
        let level = param(context.parameters, FM_PARAM_LEVEL);
        let pan = -1.0 + 2.0 * param(context.parameters, FM_PARAM_PAN);
        let bend_range = param(context.parameters, FM_PARAM_BEND) * 24.0;
        let feedback = param(context.parameters, FM_PARAM_FEEDBACK) * FM_FEEDBACK_MAX;
        let op_digital = param(context.parameters, FM_PARAM_EG_MODE) >= 0.5;
        let amp_digital = param(context.parameters, FM_PARAM_AMP_EG_MODE) >= 0.5;
        let amp_attack_seconds = FM_SYNTH_PARAMS[FM_PARAM_AMP_ATTACK as usize - 1]
            .normalized_to_plain(param(context.parameters, FM_PARAM_AMP_ATTACK))
            as f32;
        let amp_decay_seconds = FM_SYNTH_PARAMS[FM_PARAM_AMP_DECAY as usize - 1]
            .normalized_to_plain(param(context.parameters, FM_PARAM_AMP_DECAY))
            as f32;
        let amp_sustain = param(context.parameters, FM_PARAM_AMP_SUSTAIN);
        let amp_release_seconds = FM_SYNTH_PARAMS[FM_PARAM_AMP_RELEASE as usize - 1]
            .normalized_to_plain(param(context.parameters, FM_PARAM_AMP_RELEASE))
            as f32;
        let amp_attack_samples = (amp_attack_seconds.max(0.001) * sample_rate).max(1.0);
        let amp_decay_samples = (amp_decay_seconds.max(0.001) * sample_rate).max(1.0);
        let amp_release_samples = (amp_release_seconds.max(0.001) * sample_rate).max(1.0);
        let gain_db = FM_SYNTH_PARAMS[FM_PARAM_GAIN as usize - 1]
            .normalized_to_plain(param(context.parameters, FM_PARAM_GAIN)) as f32;
        let amp_runtime = WavetableAmpRuntime {
            attack_inc: 1.0 / amp_attack_samples,
            decay_inc: (1.0 - amp_sustain).max(0.0) / amp_decay_samples,
            sustain: amp_sustain,
            release_samples: amp_release_samples,
            attack_coeff: if amp_digital {
                0.0
            } else {
                1.0 - (-4.6 / amp_attack_samples).exp()
            },
            decay_coeff: if amp_digital {
                0.0
            } else {
                1.0 - (-4.6 / amp_decay_samples).exp()
            },
            release_coeff: if amp_digital {
                0.0
            } else {
                (-6.9 / amp_release_samples).exp()
            },
            velocity_amount: param(context.parameters, FM_PARAM_VELOCITY),
            gain: 10.0f32.powf(gain_db / 20.0),
            digital: amp_digital,
        };

        let inv_tau = 1.0 / std::f32::consts::TAU;
        let mut runtime = [FmOpRuntime {
            freq_ratio: 1.0,
            waveform: 0,
            use_wavetable: false,
            wt_position: 0.0,
            enabled: true,
            level: 0.0,
            attack_inc: 1.0,
            decay_inc: 0.0,
            sustain: 0.0,
            release_samples: 1.0,
            attack_coeff: 0.0,
            decay_coeff: 0.0,
            release_coeff: 0.0,
        }; FM_OPERATOR_COUNT];
        for op in 0..FM_OPERATOR_COUNT {
            let descriptor = |offset: usize| {
                &FM_SYNTH_PARAMS
                    [fm_operator_parameter_id(op, offset) as usize - 1]
            };
            let ratio = descriptor(FM_OP_RATIO).normalized_to_plain(param(
                context.parameters,
                fm_operator_parameter_id(op, FM_OP_RATIO),
            )) as f32;
            let fine = descriptor(FM_OP_FINE).normalized_to_plain(param(
                context.parameters,
                fm_operator_parameter_id(op, FM_OP_FINE),
            )) as f32;
            let op_level = param(
                context.parameters,
                fm_operator_parameter_id(op, FM_OP_LEVEL),
            );
            let attack_seconds = descriptor(FM_OP_ATTACK).normalized_to_plain(param(
                context.parameters,
                fm_operator_parameter_id(op, FM_OP_ATTACK),
            )) as f32;
            let decay_seconds = descriptor(FM_OP_DECAY).normalized_to_plain(param(
                context.parameters,
                fm_operator_parameter_id(op, FM_OP_DECAY),
            )) as f32;
            let sustain = param(
                context.parameters,
                fm_operator_parameter_id(op, FM_OP_SUSTAIN),
            );
            let release_seconds = descriptor(FM_OP_RELEASE).normalized_to_plain(param(
                context.parameters,
                fm_operator_parameter_id(op, FM_OP_RELEASE),
            )) as f32;
            let waveform = discrete(
                context.parameters,
                fm_operator_waveform_id(op),
                FM_WAVEFORM_COUNT,
            );
            let use_wavetable = param(context.parameters, fm_operator_mode_id(op)) >= 0.5;
            let wt_position = param(context.parameters, fm_operator_wt_pos_id(op));
            let enabled = param(context.parameters, fm_operator_enable_id(op)) >= 0.5;
            let attack_samples = (attack_seconds.max(0.001) * sample_rate).max(1.0);
            let decay_samples = (decay_seconds.max(0.001) * sample_rate).max(1.0);
            let release_samples = (release_seconds.max(0.001) * sample_rate).max(1.0);
            runtime[op] = FmOpRuntime {
                freq_ratio: ratio * 2.0f32.powf(fine / 1200.0),
                waveform,
                use_wavetable,
                wt_position,
                enabled,
                level: op_level,
                attack_inc: 1.0 / attack_samples,
                decay_inc: (1.0 - sustain).max(0.0) / decay_samples,
                sustain,
                release_samples,
                attack_coeff: if op_digital {
                    0.0
                } else {
                    1.0 - (-4.6 / attack_samples).exp()
                },
                decay_coeff: if op_digital {
                    0.0
                } else {
                    1.0 - (-4.6 / decay_samples).exp()
                },
                release_coeff: if op_digital {
                    0.0
                } else {
                    (-6.9 / release_samples).exp()
                },
            };
        }
        let pan_angle = (pan.clamp(-1.0, 1.0) + 1.0) * std::f32::consts::FRAC_PI_4;
        let pan_left = pan_angle.cos();
        let pan_right = pan_angle.sin();

        let Some(output_bus) = context.outputs.first_mut() else {
            return true;
        };
        let mut channel_iter = output_bus.channels.iter_mut();
        let Some(left_slice) = channel_iter.next() else {
            return true;
        };
        let right_slice = channel_iter.next();
        let left_len = n.min(left_slice.len());
        let left = &mut left_slice[..left_len];
        let mut right = right_slice.map(|slice| {
            let len = n.min(slice.len());
            &mut slice[..len]
        });

        let events: &[MidiEvent] = context
            .midi_in
            .first()
            .map(|buffer| buffer.as_slice())
            .unwrap_or(&[]);
        let mut event_index = 0usize;
        for sample in 0..n {
            while event_index < events.len() && events[event_index].offset() as usize <= sample {
                let event = events[event_index];
                self.apply_midi_event(event, &runtime, &amp_runtime);
                event_index += 1;
            }
            let mut out_left = 0.0f32;
            let mut out_right = 0.0f32;
            for voice in &mut self.voices {
                if !voice.active {
                    continue;
                }
                for op in 0..FM_OPERATOR_COUNT {
                    let rt = &runtime[op];
                    let mut envelope = voice.envelopes[op];
                    let mut stage = voice.stages[op];
                    match stage {
                        WavetableAmpStage::Attack => {
                            if op_digital {
                                envelope += rt.attack_inc;
                                if envelope >= 1.0 {
                                    envelope = 1.0;
                                    stage = WavetableAmpStage::Decay;
                                }
                            } else {
                                envelope += (1.0 - envelope) * rt.attack_coeff;
                                if envelope >= 0.998 {
                                    envelope = 1.0;
                                    stage = WavetableAmpStage::Decay;
                                }
                            }
                        }
                        WavetableAmpStage::Decay => {
                            if op_digital {
                                envelope -= rt.decay_inc;
                                if envelope <= rt.sustain {
                                    envelope = rt.sustain;
                                    stage = WavetableAmpStage::Sustain;
                                }
                            } else {
                                envelope += (rt.sustain - envelope) * rt.decay_coeff;
                                if (envelope - rt.sustain).abs() <= 0.002 {
                                    envelope = rt.sustain;
                                    stage = WavetableAmpStage::Sustain;
                                }
                            }
                        }
                        WavetableAmpStage::Sustain => {
                            envelope = rt.sustain;
                        }
                        WavetableAmpStage::Release => {
                            if op_digital {
                                envelope -= voice.release_steps[op];
                            } else {
                                envelope *= rt.release_coeff;
                            }
                            if envelope <= 0.0005 {
                                envelope = 0.0;
                            }
                        }
                    }
                    voice.envelopes[op] = envelope;
                    voice.stages[op] = stage;
                }
                let mut amp_envelope = voice.amp_envelope;
                let mut amp_stage = voice.amp_stage;
                match amp_stage {
                    WavetableAmpStage::Attack => {
                        if amp_runtime.digital {
                            amp_envelope += amp_runtime.attack_inc;
                            if amp_envelope >= 1.0 {
                                amp_envelope = 1.0;
                                amp_stage = WavetableAmpStage::Decay;
                            }
                        } else {
                            amp_envelope += (1.0 - amp_envelope) * amp_runtime.attack_coeff;
                            if amp_envelope >= 0.998 {
                                amp_envelope = 1.0;
                                amp_stage = WavetableAmpStage::Decay;
                            }
                        }
                    }
                    WavetableAmpStage::Decay => {
                        if amp_runtime.digital {
                            amp_envelope -= amp_runtime.decay_inc;
                            if amp_envelope <= amp_runtime.sustain {
                                amp_envelope = amp_runtime.sustain;
                                amp_stage = WavetableAmpStage::Sustain;
                            }
                        } else {
                            amp_envelope +=
                                (amp_runtime.sustain - amp_envelope) * amp_runtime.decay_coeff;
                            if (amp_envelope - amp_runtime.sustain).abs() <= 0.002 {
                                amp_envelope = amp_runtime.sustain;
                                amp_stage = WavetableAmpStage::Sustain;
                            }
                        }
                    }
                    WavetableAmpStage::Sustain => {
                        amp_envelope = amp_runtime.sustain;
                    }
                    WavetableAmpStage::Release => {
                        if amp_runtime.digital {
                            amp_envelope -= voice.amp_release_step;
                        } else {
                            amp_envelope *= amp_runtime.release_coeff;
                        }
                        if amp_envelope <= 0.0005 {
                            amp_envelope = 0.0;
                        }
                    }
                }
                voice.amp_envelope = amp_envelope;
                voice.amp_stage = amp_stage;
                if voice.amp_stage == WavetableAmpStage::Release && voice.amp_envelope <= 0.0005 {
                    voice.active = false;
                    continue;
                }
                let base_semis = f32::from(voice.key) - 69.0
                    + pitch
                    + octave * 12.0
                    + self.pitch_bend[usize::from(voice.channel & 0x0F)] * bend_range;
                let base_freq = 440.0 * 2.0f32.powf(base_semis / 12.0);
                let mut raw = [0.0f32; FM_OPERATOR_COUNT];
                for &op in &order {
                    let op = op as usize;
                    if !runtime[op].enabled {
                        raw[op] = 0.0;
                        continue;
                    }
                    let mut phase_mod = 0.0f32;
                    for (from, &mask) in targets.iter().enumerate() {
                        if mask & (1u8 << op) != 0 {
                            phase_mod += raw[from]
                                * voice.envelopes[from]
                                * runtime[from].level
                                * FM_MOD_INDEX_MAX;
                        }
                    }
                    if op == FM_OPERATOR_COUNT - 1 {
                        phase_mod += feedback * voice.feedback_state;
                    }
                    let phase_cycles = voice.phases[op] + phase_mod * inv_tau;
                    raw[op] = if runtime[op].use_wavetable {
                        wavetable_bank.tables[op].sample(phase_cycles, runtime[op].wt_position)
                    } else {
                        fm_waveform_lookup(
                            self.waveforms,
                            runtime[op].waveform,
                            phase_cycles,
                        )
                    };
                    let phase_inc =
                        (base_freq * runtime[op].freq_ratio / sample_rate).clamp(0.0, 0.49);
                    voice.phases[op] = (voice.phases[op] + phase_inc).fract();
                }
                voice.feedback_state = if runtime[FM_OPERATOR_COUNT - 1].enabled {
                    raw[FM_OPERATOR_COUNT - 1]
                        * voice.envelopes[FM_OPERATOR_COUNT - 1]
                        * runtime[FM_OPERATOR_COUNT - 1].level
                } else {
                    0.0
                };
                let mut carrier = 0.0f32;
                for op in 0..FM_OPERATOR_COUNT {
                    if carriers & (1u8 << op) != 0 && runtime[op].enabled {
                        carrier += raw[op] * voice.envelopes[op] * runtime[op].level;
                    }
                }
                let velocity_factor = 1.0 - amp_runtime.velocity_amount
                    + amp_runtime.velocity_amount * voice.velocity.clamp(0.0, 1.0);
                let amplitude = carrier
                    * voice.amp_envelope
                    * velocity_factor
                    * level
                    * amp_runtime.gain
                    * carrier_scale;
                out_left += amplitude * pan_left;
                out_right += amplitude * pan_right;
            }
            if let Some(slot) = left.get_mut(sample) {
                *slot = module_sanitize(out_left);
            }
            if let Some(slot) = right
                .as_deref_mut()
                .and_then(|buffer| buffer.get_mut(sample))
            {
                *slot = module_sanitize(out_right);
            }
        }
        true
    }

    fn all_notes_off(&mut self) {
        self.voices.fill(FmSynthVoice::SILENT);
    }
}

// ---------------------------------------------------------------------------------------------
// Sampler (one-shot/loop, forward/reverse/ping-pong, poly/mono free, Signalsmith Stretch)
// ---------------------------------------------------------------------------------------------

const SAMPLER_MAX_VOICES: usize = 8;
/// Upper bound on the host maximum block size accepted by the Sampler. Each voice preallocates
/// a 16x-interleaved Stretch input buffer, so 16384 already reserves ~20 MiB across 8 voices.
const SAMPLER_MAX_BLOCK_SIZE: usize = 16384;
/// Minimum and maximum of the logarithmic Varispeed and Time stretch multipliers.
const SAMPLER_RATIO_MIN: f32 = 0.25;
const SAMPLER_RATIO_MAX: f32 = 4.0;
/// Preallocated Signalsmith input buffer size relative to the maximum block size (varispeed max
/// 4x divided by the minimum stretch ratio 0.25x).
const SAMPLER_STRETCH_INPUT_FACTOR: usize = 16;

const SAMPLER_ADSR_ATTACK: u8 = 0;
const SAMPLER_ADSR_DECAY: u8 = 1;
const SAMPLER_ADSR_SUSTAIN: u8 = 2;
const SAMPLER_ADSR_RELEASE: u8 = 3;

#[derive(Clone, Copy)]
struct SamplerAdsr {
    attack_step: f32,
    decay_step: f32,
    sustain: f32,
    release_time: f32,
}

#[derive(Clone, Copy)]
struct SamplerRuntime {
    /// Non-looping mode (One-shot or ADSR): playback stops at the playback end.
    one_shot: bool,
    /// ADSR play mode: amplitude is shaped by the ADSR envelope and note-off releases it.
    adsr: bool,
    /// Anti-click start/end fades and loop/note-off crossfade duration (seconds).
    crossfade_sec: f32,
    /// 0 = forward, 1 = reverse, 2 = ping-pong.
    direction: usize,
    mono: bool,
    pitch_semis: f32,
    finetune_semis: f32,
    varispeed: f32,
    stretch: f32,
    level: f32,
    pan_left: f32,
    pan_right: f32,
    root: f32,
    /// Normalized (`0..=1`) playback region and loop zone.
    start: f32,
    end: f32,
    loop_start: f32,
    loop_end: f32,
    /// 0 = Glide Off, 1 = Glide On (glide only when notes overlap / legato).
    glide_mode: usize,
    /// 0 = single selected slot, 1 = round robin, 2 = random.
    sample_mode: usize,
    selected_sample: usize,
}

/// Source frame bounds of one voice's sample (absolute frames, `end` exclusive-ish last index).
#[derive(Clone, Copy)]
struct SamplerBounds {
    start: f64,
    end: f64,
    loop_start: f64,
    loop_end: f64,
}

fn sampler_bounds(frames: usize, rt: &SamplerRuntime) -> SamplerBounds {
    let len = frames as f64;
    if frames == 0 {
        return SamplerBounds {
            start: 0.0,
            end: 0.0,
            loop_start: 0.0,
            loop_end: 0.0,
        };
    }
    let start_norm = rt.start.clamp(0.0, 1.0).min(rt.end.clamp(0.0, 1.0)) as f64;
    let end_norm = rt.start.clamp(0.0, 1.0).max(rt.end.clamp(0.0, 1.0)) as f64;
    let mut start = (start_norm * len).floor();
    let mut end = (end_norm * len).ceil();
    start = start.clamp(0.0, (len - 1.0).max(0.0));
    if end <= start {
        end = start + 1.0;
    }
    end = end.clamp(start + 1.0, len);
    let loop_start_norm = rt
        .loop_start
        .clamp(0.0, 1.0)
        .min(rt.loop_end.clamp(0.0, 1.0)) as f64;
    let loop_end_norm = rt
        .loop_start
        .clamp(0.0, 1.0)
        .max(rt.loop_end.clamp(0.0, 1.0)) as f64;
    let mut loop_start = (loop_start_norm * len).floor();
    let mut loop_end = (loop_end_norm * len).ceil();
    loop_start = loop_start.clamp(start, (end - 1.0).max(start));
    loop_end = loop_end.clamp(start + 1.0, end);
    if loop_end <= loop_start {
        loop_end = (loop_start + 1.0).min(end);
    }
    if loop_end <= loop_start {
        loop_start = (loop_end - 1.0).max(start);
    }
    SamplerBounds {
        start,
        end,
        loop_start,
        loop_end,
    }
}

struct SamplerVoice {
    active: bool,
    key: u8,
    channel: u8,
    velocity: f32,
    target_velocity: f32,
    releasing: bool,
    release_gain: f32,
    /// Source frame (non-stretch) or input read cursor (stretch).
    position: f64,
    /// Ping-pong direction (`+1.0` or `-1.0`).
    ping_dir: f64,
    /// One-shot source exhausted (stretch mode keeps rendering a silent tail).
    finished: bool,
    /// Remaining output frames of silence fed to the Stretch engine after a one-shot ended.
    tail_output_frames: usize,
    age: u64,
    /// Sample slot used by this voice.
    sample_index: usize,
    /// Current gliding MIDI key and target key (equal when not gliding).
    current_key: f32,
    target_key: f32,
    bounds: SamplerBounds,
    /// Crossfade fade-in already applied since note-on (`0..=1`).
    fade_in: f32,
    /// ADSR envelope stage, current level and release slope.
    adsr_stage: u8,
    adsr_level: f32,
    adsr_release_step: f32,
    stretch: Stretch,
    stretch_input: Vec<f32>,
    stretch_output: Vec<f32>,
}

impl SamplerVoice {
    fn inactive(sample_rate: f64, max_block_size: usize) -> Self {
        // Use a shorter analysis window than Signalsmith's 120 ms default so one-shot playback
        // starts quickly, while staying large enough for clean low-register stretching.
        let block_length = ((sample_rate * 0.04) as usize)
            .next_power_of_two()
            .clamp(1024, 8192);
        let interval = (block_length / 4).max(256);
        let mut stretch = Stretch::new(2, block_length, interval);
        stretch.reset();
        Self {
            active: false,
            key: 60,
            channel: 0,
            velocity: 1.0,
            target_velocity: 1.0,
            releasing: false,
            release_gain: 1.0,
            position: 0.0,
            ping_dir: 1.0,
            finished: false,
            tail_output_frames: 0,
            age: 0,
            sample_index: 0,
            current_key: 60.0,
            target_key: 60.0,
            bounds: SamplerBounds {
                start: 0.0,
                end: 0.0,
                loop_start: 0.0,
                loop_end: 0.0,
            },
            fade_in: 0.0,
            adsr_stage: SAMPLER_ADSR_SUSTAIN,
            adsr_level: 1.0,
            adsr_release_step: 0.0,
            stretch,
            stretch_input: vec![0.0; max_block_size.saturating_mul(SAMPLER_STRETCH_INPUT_FACTOR).saturating_add(8) * 2],
            stretch_output: vec![0.0; max_block_size.saturating_add(8) * 2],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reset_playback(
        &mut self,
        key: u8,
        channel: u8,
        velocity: f32,
        age: u64,
        reverse: bool,
        sample_index: usize,
        sample: &SampleBuffer,
        rt: &SamplerRuntime,
    ) {
        let bounds = sampler_bounds(sample.frames(), rt);
        self.active = true;
        self.key = key;
        self.channel = channel & 0x0F;
        self.velocity = velocity;
        self.target_velocity = velocity;
        self.releasing = false;
        self.release_gain = 1.0;
        self.finished = false;
        self.tail_output_frames = 0;
        self.age = age;
        self.ping_dir = 1.0;
        self.sample_index = sample_index;
        self.current_key = key as f32;
        self.target_key = key as f32;
        self.bounds = bounds;
        self.fade_in = 0.0;
        if rt.adsr {
            self.adsr_stage = SAMPLER_ADSR_ATTACK;
            self.adsr_level = 0.0;
        } else {
            self.adsr_stage = SAMPLER_ADSR_SUSTAIN;
            self.adsr_level = 1.0;
        }
        self.adsr_release_step = 0.0;
        self.position = if reverse && sample.frames() > 0 {
            (bounds.end - 1.0).max(bounds.start)
        } else {
            bounds.start
        };
        self.stretch.reset();
    }
}

fn advance_adsr(
    voice: &mut SamplerVoice,
    adsr: SamplerAdsr,
    sample_rate: f32,
    frames: f32,
) {
    match voice.adsr_stage {
        SAMPLER_ADSR_ATTACK => {
            voice.adsr_level += adsr.attack_step * frames;
            if voice.adsr_level >= 1.0 {
                voice.adsr_level = 1.0;
                voice.adsr_stage = SAMPLER_ADSR_DECAY;
            }
        }
        SAMPLER_ADSR_DECAY => {
            voice.adsr_level -= adsr.decay_step * frames;
            if voice.adsr_level <= adsr.sustain {
                voice.adsr_level = adsr.sustain;
                voice.adsr_stage = SAMPLER_ADSR_SUSTAIN;
            }
        }
        SAMPLER_ADSR_SUSTAIN => {
            // Follow live sustain changes smoothly without a step click.
            let coeff = (frames * 0.002).clamp(0.0, 1.0);
            voice.adsr_level += (adsr.sustain - voice.adsr_level) * coeff;
        }
        SAMPLER_ADSR_RELEASE => {
            if voice.adsr_release_step <= 0.0 {
                let release_frames = (adsr.release_time * sample_rate).max(1.0);
                voice.adsr_release_step = voice.adsr_level / release_frames;
            }
            voice.adsr_level -= voice.adsr_release_step * frames;
            if voice.adsr_level <= 0.0 {
                voice.adsr_level = 0.0;
            }
        }
        _ => {}
    }
}

fn trigger_adsr_release(voice: &mut SamplerVoice) {
    if voice.adsr_stage != SAMPLER_ADSR_RELEASE {
        voice.adsr_stage = SAMPLER_ADSR_RELEASE;
        voice.adsr_release_step = 0.0;
    }
}

/// Source-frame length of the anti-click crossfade for one read step.
fn crossfade_source_frames(rt: &SamplerRuntime, sample_rate: f64, step: f64) -> f64 {
    f64::from(rt.crossfade_sec.max(0.0)) * sample_rate * step.abs()
}

/// Reads one sample frame with anti-click start/end fades and loop crossfade blending, and
/// advances the voice's one-time start fade. Runs on the audio thread without allocation.
fn read_voice_sample(
    sample: &SampleBuffer,
    voice: &mut SamplerVoice,
    rt: &SamplerRuntime,
    sample_rate: f64,
    step: f64,
) -> (f32, f32) {
    let position = voice.position;
    let mut left = SamplerModule::sample_frame(sample, 0, position);
    let mut right = SamplerModule::sample_frame(sample, 1, position);
    let xfade_source = crossfade_source_frames(rt, sample_rate, step);
    if !rt.one_shot {
        let loop_len = voice.bounds.loop_end - voice.bounds.loop_start;
        let xfade = xfade_source.min(loop_len * 0.5);
        if xfade > 1.0 {
            match rt.direction {
                0
                    if position >= voice.bounds.loop_end - xfade
                        && position < voice.bounds.loop_end =>
                {
                    let mix = ((position - (voice.bounds.loop_end - xfade)) / xfade)
                        .clamp(0.0, 1.0) as f32;
                    let head_position = voice.bounds.loop_start + f64::from(mix) * xfade;
                    let head_left = SamplerModule::sample_frame(sample, 0, head_position);
                    let head_right = SamplerModule::sample_frame(sample, 1, head_position);
                    left = left * (1.0 - mix) + head_left * mix;
                    right = right * (1.0 - mix) + head_right * mix;
                }
                1 if position < voice.bounds.loop_start + xfade => {
                    let mix = ((voice.bounds.loop_start + xfade - position) / xfade)
                        .clamp(0.0, 1.0) as f32;
                    let head_position = voice.bounds.loop_end - f64::from(mix) * xfade;
                    let head_left = SamplerModule::sample_frame(sample, 0, head_position);
                    let head_right = SamplerModule::sample_frame(sample, 1, head_position);
                    left = left * (1.0 - mix) + head_left * mix;
                    right = right * (1.0 - mix) + head_right * mix;
                }
                _ => {}
            }
        }
    }
    let mut fade = if xfade_source > 1.0 {
        let fade_step = (1.0 / xfade_source) as f32;
        let fade = voice.fade_in;
        voice.fade_in = (voice.fade_in + fade_step).min(1.0);
        fade
    } else {
        voice.fade_in = 1.0;
        1.0
    };
    if rt.one_shot && xfade_source > 1.0 {
        let end_fade = if rt.direction == 1 {
            ((position - voice.bounds.start) / xfade_source).clamp(0.0, 1.0) as f32
        } else {
            (((voice.bounds.end - 1.0) - position) / xfade_source).clamp(0.0, 1.0) as f32
        };
        fade = fade.min(end_fade);
    }
    (left * fade, right * fade)
}

const SAMPLER_MONO_HELD_NOTES: usize = 16;

struct SamplerModule {
    control: Arc<ModuleControl>,
    samples: [Arc<SampleBuffer>; SAMPLER_SAMPLE_SLOTS],
    max_block_size: usize,
    /// Input + output latency of the Signalsmith Stretch engine (samples), reported to the
    /// graph for delay compensation while time stretch is enabled.
    stretch_latency_samples: u32,
    voices: [SamplerVoice; SAMPLER_MAX_VOICES],
    next_age: u64,
    pitch_bend: f32,
    mono_started: bool,
    mono_note_started: bool,
    mono_held: [u8; SAMPLER_MONO_HELD_NOTES],
    mono_held_len: usize,
    round_robin_cursor: usize,
    rng: u64,
    was_stretching: bool,
    recorder: Arc<RecorderBuffer>,
}

impl SamplerModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        let samples = load_preview_samples(&control);
        let recorder = Arc::new(RecorderBuffer::new(48_000.0));
        Self {
            control,
            samples,
            max_block_size: 2048,
            stretch_latency_samples: 0,
            voices: std::array::from_fn(|_| SamplerVoice::inactive(48_000.0, 2048)),
            next_age: 1,
            pitch_bend: 0.0,
            mono_started: false,
            mono_note_started: false,
            mono_held: [0; SAMPLER_MONO_HELD_NOTES],
            mono_held_len: 0,
            round_robin_cursor: 0,
            rng: 0x9E37_79B9_7F4A_7C15,
            was_stretching: false,
            recorder,
        }
    }

    /// Chooses one loaded sample slot according to the playback mode.
    fn pick_sample(&mut self, rt: &SamplerRuntime) -> Option<usize> {
        match rt.sample_mode {
            1 => {
                if self.samples.iter().all(|sample| sample.is_empty()) {
                    return None;
                }
                for _ in 0..SAMPLER_SAMPLE_SLOTS {
                    let candidate = self.round_robin_cursor;
                    self.round_robin_cursor = (candidate + 1) % SAMPLER_SAMPLE_SLOTS;
                    if !self.samples[candidate].is_empty() {
                        return Some(candidate);
                    }
                }
                None
            }
            2 => {
                let loaded = self
                    .samples
                    .iter()
                    .filter(|sample| !sample.is_empty())
                    .count();
                if loaded == 0 {
                    return None;
                }
                self.rng = self
                    .rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let target = ((self.rng >> 33) as usize) % loaded;
                let mut seen = 0usize;
                for (index, sample) in self.samples.iter().enumerate() {
                    if sample.is_empty() {
                        continue;
                    }
                    if seen == target {
                        return Some(index);
                    }
                    seen += 1;
                }
                None
            }
            _ => {
                let selected = rt.selected_sample.min(SAMPLER_SAMPLE_SLOTS - 1);
                if self.samples[selected].is_empty() {
                    None
                } else {
                    Some(selected)
                }
            }
        }
    }

    fn start_voice(
        &mut self,
        key: u8,
        channel: u8,
        velocity: f32,
        rt: &SamplerRuntime,
        reverse: bool,
    ) {
        let Some(sample_index) = self.pick_sample(rt) else {
            return;
        };
        let slot = self
            .voices
            .iter()
            .position(|voice| !voice.active)
            .unwrap_or_else(|| {
                self.voices
                    .iter()
                    .enumerate()
                    .min_by(|(_, left), (_, right)| {
                        left.age
                            .cmp(&right.age)
                            .then_with(|| left.velocity.total_cmp(&right.velocity))
                    })
                    .map(|(index, _)| index)
                    .unwrap_or(0)
            });
        let age = self.next_age;
        self.next_age = self.next_age.wrapping_add(1);
        let velocity = if velocity.is_finite() {
            velocity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let SamplerModule { voices, samples, .. } = self;
        let Some(voice) = voices.get_mut(slot) else {
            return;
        };
        let Some(sample) = samples.get(sample_index) else {
            return;
        };
        voice.reset_playback(key, channel, velocity, age, reverse, sample_index, sample, rt);
    }

    fn glide_voice_index(&self) -> Option<usize> {
        self.voices
            .iter()
            .enumerate()
            .filter(|(_, voice)| voice.active && !voice.finished && !voice.releasing)
            .max_by_key(|(_, voice)| voice.age)
            .map(|(index, _)| index)
    }

    /// Crossfades active monophonic voices out instead of cutting them abruptly on a new note.
    fn fade_out_mono_voices(&mut self) {
        for voice in &mut self.voices {
            if voice.active && !voice.releasing {
                voice.releasing = true;
            }
        }
    }

    fn push_mono_held(&mut self, key: u8) {
        if let Some(index) = self.mono_held[..self.mono_held_len]
            .iter()
            .position(|held| *held == key)
        {
            self.mono_held.copy_within(index + 1..self.mono_held_len, index);
            self.mono_held_len -= 1;
        }
        if self.mono_held_len >= SAMPLER_MONO_HELD_NOTES {
            self.mono_held.copy_within(1.., 0);
            self.mono_held_len = SAMPLER_MONO_HELD_NOTES - 1;
        }
        self.mono_held[self.mono_held_len] = key;
        self.mono_held_len += 1;
    }

    fn remove_mono_held(&mut self, key: u8) {
        if let Some(index) = self.mono_held[..self.mono_held_len]
            .iter()
            .position(|held| *held == key)
        {
            self.mono_held.copy_within(index + 1..self.mono_held_len, index);
            self.mono_held_len -= 1;
        }
    }

    fn release_notes(&mut self, key: u8, channel: u8, rt: &SamplerRuntime, all: bool) {
        let channel = channel & 0x0F;
        for voice in &mut self.voices {
            if !voice.active {
                continue;
            }
            if all {
                if rt.adsr {
                    trigger_adsr_release(voice);
                } else if rt.one_shot {
                    voice.active = false;
                } else {
                    voice.releasing = true;
                }
                continue;
            }
            if voice.key != key || voice.channel != channel {
                continue;
            }
            if rt.adsr {
                trigger_adsr_release(voice);
            } else if !rt.one_shot && !voice.releasing {
                voice.releasing = true;
            }
        }
    }

    fn panic(&mut self) {
        for voice in &mut self.voices {
            voice.active = false;
        }
    }

    fn handle_event(&mut self, event: MidiEvent, rt: &SamplerRuntime) {
        match event {
            MidiEvent::NoteOn {
                channel,
                key,
                velocity,
                ..
            } if velocity > 0.0 => {
                let channel = channel.min(15);
                if rt.mono {
                    let overlapping = self.mono_held_len > 0;
                    self.push_mono_held(key);
                    let should_glide =
                        self.mono_note_started && overlapping && rt.glide_mode != 0;
                    if should_glide {
                        if let Some(index) = self.glide_voice_index() {
                            self.mono_started = true;
                            let velocity = if velocity.is_finite() {
                                velocity.clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            let voice = &mut self.voices[index];
                            voice.key = key;
                            voice.channel = channel;
                            voice.target_key = key as f32;
                            voice.target_velocity = velocity;
                            voice.releasing = false;
                            voice.release_gain = 1.0;
                            if rt.adsr && voice.adsr_stage == SAMPLER_ADSR_RELEASE {
                                voice.adsr_stage = SAMPLER_ADSR_ATTACK;
                                voice.adsr_release_step = 0.0;
                            }
                            return;
                        }
                    }
                    self.mono_started = true;
                    self.mono_note_started = true;
                    self.fade_out_mono_voices();
                    self.start_voice(key, channel, velocity, rt, rt.direction == 1);
                } else {
                    self.start_voice(key, channel, velocity, rt, rt.direction == 1);
                }
            }
            MidiEvent::NoteOn { channel, key, .. } | MidiEvent::NoteOff { channel, key, .. } => {
                let channel = channel.min(15);
                if rt.mono {
                    self.remove_mono_held(key);
                    if self.mono_note_started && self.mono_held_len == 0 {
                        if rt.adsr || !rt.one_shot {
                            if let Some(index) = self.glide_voice_index() {
                                let voice = &mut self.voices[index];
                                if rt.adsr {
                                    trigger_adsr_release(voice);
                                } else {
                                    voice.releasing = true;
                                }
                            }
                        }
                    } else if rt.glide_mode != 0
                        && self.mono_note_started
                        && self.mono_held_len > 0
                    {
                        let last = self.mono_held[self.mono_held_len - 1];
                        if let Some(index) = self.glide_voice_index() {
                            let voice = &mut self.voices[index];
                            voice.key = last;
                            voice.channel = channel;
                            voice.target_key = last as f32;
                            voice.releasing = false;
                            voice.release_gain = 1.0;
                        }
                    }
                } else {
                    self.release_notes(key, channel, rt, false);
                }
            }
            MidiEvent::PitchBend { value, .. } => {
                self.pitch_bend =
                    ((f32::from(value.min(16_383)) - 8192.0) / 8192.0).clamp(-1.0, 1.0);
            }
            MidiEvent::ControlChange {
                controller: 120 | 123,
                ..
            } => {
                if rt.mono {
                    self.panic();
                    // Keep the mono free-running voice stopped until the next explicit NoteOn
                    // (otherwise All Sound Off / panic would immediately restart the sample).
                    self.mono_started = true;
                    self.mono_note_started = false;
                    self.mono_held_len = 0;
                } else {
                    self.release_notes(0, 0, rt, true);
                }
            }
            _ => {}
        }
    }

    fn sample_frame(sample: &SampleBuffer, channel: usize, position: f64) -> f32 {
        if sample.is_empty() {
            return 0.0;
        }
        sample.sample_linear_f64(channel, position)
    }

    /// Advances `position` for one source read and returns `true` when a one-shot playback
    /// reached the end of its playback region.
    #[allow(clippy::too_many_arguments)]
    fn advance_source(
        position: &mut f64,
        ping_dir: &mut f64,
        step: f64,
        bounds: SamplerBounds,
        loop_xfade: f64,
        rt: &SamplerRuntime,
    ) -> bool {
        if rt.one_shot {
            if rt.direction == 1 {
                *position -= step;
                *position <= bounds.start
            } else {
                *position += step;
                *position >= bounds.end - 1.0
            }
        } else {
            let loop_start = bounds.loop_start;
            let loop_end = bounds.loop_end;
            let loop_len = (loop_end - loop_start).max(1.0);
            match rt.direction {
                1 => {
                    *position -= step;
                    if *position < loop_start {
                        let xfade = loop_xfade.min(loop_len * 0.5);
                        if xfade > 1.0 && loop_len > xfade + 1.0 {
                            let effective = loop_len - xfade;
                            let overshoot = loop_start - *position;
                            *position =
                                (loop_end - xfade) - (overshoot % effective);
                        } else {
                            *position = loop_start
                                + (*position - loop_start).rem_euclid(loop_len);
                        }
                    }
                    false
                }
                2 => {
                    let max_pos = (loop_end - 1.0).max(loop_start);
                    let span = max_pos - loop_start;
                    if span <= 0.0 {
                        *position = loop_start;
                        return false;
                    }
                    let period = 2.0 * span;
                    *position += step * *ping_dir;
                    if *position >= max_pos || *position < loop_start {
                        let folded = (*position - loop_start).rem_euclid(period);
                        if folded <= span {
                            *position = loop_start + folded;
                            *ping_dir = 1.0;
                        } else {
                            *position = loop_start + (period - folded);
                            *ping_dir = -1.0;
                        }
                    }
                    false
                }
                _ => {
                    *position += step;
                    if *position >= loop_end {
                        let xfade = loop_xfade.min(loop_len * 0.5);
                        if xfade > 1.0 && loop_len > xfade + 1.0 {
                            let effective = loop_len - xfade;
                            let overshoot = *position - loop_end;
                            *position = loop_start + xfade + (overshoot % effective);
                        } else {
                            *position = loop_start
                                + (*position - loop_start).rem_euclid(loop_len);
                        }
                    }
                    false
                }
            }
        }
    }
}

impl BuiltinModule for SamplerModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Sampler
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        if max_block_size > SAMPLER_MAX_BLOCK_SIZE {
            return Err(HostError::InvalidState(
                "Sampler maximum block size is too large (maximum 16384)",
            ));
        }
        self.max_block_size = max_block_size;
        self.voices = std::array::from_fn(|_| SamplerVoice::inactive(sample_rate, max_block_size));
        self.stretch_latency_samples = self
            .voices
            .first()
            .map(|voice| {
                voice
                    .stretch
                    .input_latency()
                    .saturating_add(voice.stretch.output_latency())
                    .min(u32::MAX as usize) as u32
            })
            .unwrap_or(0);
        self.next_age = 1;
        self.pitch_bend = 0.0;
        self.mono_started = false;
        self.mono_note_started = false;
        self.mono_held_len = 0;
        self.round_robin_cursor = 0;
        self.rng = 0x9E37_79B9_7F4A_7C15;
        self.was_stretching = false;
        self.recorder = configure_module_recorder(&self.control, sample_rate);
        self.control.set_phase(0.0);
        Ok(())
    }

    fn latency_samples(&self) -> u32 {
        if self.control.parameter(7) >= 0.5 {
            self.stretch_latency_samples
        } else {
            0
        }
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !context.sample_rate.is_finite()
            || context.sample_rate <= 0.0
            || context.parameters.len() < SAMPLER_PARAMS.len()
            || n > self.max_block_size
        {
            return false;
        }
        let sample_rate = context.sample_rate;
        let sample_rate_f32 = sample_rate as f32;
        let play_mode = discrete(context.parameters, 1, 3);
        let adsr = play_mode == 2;
        let one_shot = play_mode != 1;
        let direction = discrete(context.parameters, 2, 3);
        let mono = discrete(context.parameters, 3, 2) == 1;
        let pitch_semis = -24.0 + 48.0 * param(context.parameters, 4);
        let finetune_semis = (-100.0 + 200.0 * param(context.parameters, 5)) / 100.0;
        let varispeed = SAMPLER_RATIO_MIN
            * (SAMPLER_RATIO_MAX / SAMPLER_RATIO_MIN).powf(param(context.parameters, 6));
        let timestretch = param(context.parameters, 7) >= 0.5;
        let stretch = SAMPLER_RATIO_MIN
            * (SAMPLER_RATIO_MAX / SAMPLER_RATIO_MIN).powf(param(context.parameters, 8));
        let level = param(context.parameters, 9);
        let pan = -1.0 + 2.0 * param(context.parameters, 10);
        let angle = (pan + 1.0) * std::f32::consts::FRAC_PI_4;
        let root = (param(context.parameters, 11) * 127.0).round().clamp(0.0, 127.0);
        let start = param(context.parameters, 12);
        let end = param(context.parameters, 13);
        let loop_start = param(context.parameters, 14);
        let loop_end = param(context.parameters, 15);
        let glide_mode = discrete(context.parameters, 16, 2);
        let glide_time = param(context.parameters, 17) * 2.0;
        let sample_mode = discrete(context.parameters, 18, 3);
        let selected_sample = discrete(context.parameters, 19, SAMPLER_SAMPLE_SLOTS);
        let crossfade_sec = param(context.parameters, 20) * 0.2;
        let attack_time = param(context.parameters, 21) * 5.0;
        let decay_time = param(context.parameters, 22) * 5.0;
        let sustain = param(context.parameters, 23).clamp(0.0, 1.0);
        let release_time = param(context.parameters, 24) * 5.0;
        let attack_step = 1.0 / (attack_time * sample_rate_f32).max(1.0);
        let decay_step = (1.0 - sustain).max(0.0) / (decay_time * sample_rate_f32).max(1.0);
        let adsr_runtime = SamplerAdsr {
            attack_step,
            decay_step,
            sustain,
            release_time,
        };
        let glide_coeff = if glide_mode != 0 && glide_time > 0.00001 {
            1.0 - (-1.0 / (glide_time * sample_rate_f32)).exp()
        } else {
            1.0
        };
        let smooth_time = crossfade_sec.max(0.002);
        let velocity_coeff = 1.0 - (-1.0 / (smooth_time * sample_rate_f32)).exp();
        let rt = SamplerRuntime {
            one_shot,
            adsr,
            crossfade_sec,
            direction,
            mono,
            pitch_semis,
            finetune_semis,
            varispeed,
            stretch,
            level,
            pan_left: angle.cos(),
            pan_right: angle.sin(),
            root,
            start,
            end,
            loop_start,
            loop_end,
            glide_mode,
            sample_mode,
            selected_sample,
        };
        let recording = self.control.recording_enabled();
        record_module_input(&self.recorder, recording, context);
        let events: &[MidiEvent] = context
            .midi_in
            .first()
            .map(|buffer| buffer.as_slice())
            .unwrap_or(&[]);

        let Some(output_bus) = context.outputs.first_mut() else {
            return true;
        };
        let mut channel_iter = output_bus.channels.iter_mut();
        let Some(left_slice) = channel_iter.next() else {
            return true;
        };
        let right_slice = channel_iter.next();
        let left_len = n.min(left_slice.len());
        let left = &mut left_slice[..left_len];
        let mut right = right_slice.map(|slice| {
            let len = n.min(slice.len());
            &mut slice[..len]
        });
        for slot in left.iter_mut() {
            *slot = 0.0;
        }
        if let Some(buffer) = right.as_deref_mut() {
            for slot in buffer.iter_mut() {
                *slot = 0.0;
            }
        }
        if self.samples.iter().all(|sample| sample.is_empty()) {
            return true;
        }
        if timestretch != self.was_stretching {
            self.was_stretching = timestretch;
            for voice in &mut self.voices {
                voice.stretch.reset();
            }
        }
        let release_step =
            1.0 / (rt.crossfade_sec.max(0.001) * sample_rate_f32).max(1.0);

        // Free-running monophonic mode starts on the first processed block.
        if mono && !self.mono_started {
            self.mono_started = true;
            let mono_key = root.round().clamp(0.0, 127.0) as u8;
            self.start_voice(mono_key, 0, 1.0, &rt, rt.direction == 1);
        }

        if timestretch {
            // The Stretch engine renders whole segments: split the block at MIDI event offsets so
            // note-ons/offs and pitch bends take effect at their exact sample offset instead of
            // being quantized to the block start.
            let max_input_frames = self.voices[0].stretch_input.len() / 2;
            let mut event_index = 0usize;
            let mut seg_start = 0usize;
            while seg_start < n {
                while event_index < events.len()
                    && (events[event_index].offset() as usize) <= seg_start
                {
                    self.handle_event(events[event_index], &rt);
                    event_index += 1;
                }
                let mut seg_end = n;
                if event_index < events.len() {
                    let next_offset = events[event_index].offset() as usize;
                    if next_offset < seg_end {
                        seg_end = next_offset.max(seg_start + 1);
                    }
                }
                let seg_len = seg_end - seg_start;
                let seg_glide_coeff = if rt.glide_mode != 0 && glide_time > 0.00001 {
                    1.0 - (-(seg_len as f32) / (glide_time * sample_rate_f32)).exp()
                } else {
                    1.0
                };
                let seg_velocity_coeff =
                    1.0 - (-(seg_len as f32) / (smooth_time * sample_rate_f32)).exp();
                let pitch_bend = self.pitch_bend * 2.0;
                let left_part = &mut left[seg_start..seg_end];
                let mut right_part = right
                    .as_deref_mut()
                    .map(|buffer| &mut buffer[seg_start..seg_end]);
                for voice in &mut self.voices {
                    if !voice.active {
                        continue;
                    }
                    let Some(sample) = self.samples.get(voice.sample_index) else {
                        voice.active = false;
                        continue;
                    };
                    let sample_ratio = sample.sample_rate() / sample_rate;
                    let tail = voice.finished;
                    let input_frames = if tail {
                        // Flush the Stretch engine with a 1:1 segment of silence.
                        seg_len.clamp(1, max_input_frames)
                    } else {
                        ((seg_len as f32 * rt.varispeed / rt.stretch).ceil() as usize)
                            .clamp(1, max_input_frames)
                    };
                    let loop_xfade = crossfade_source_frames(&rt, sample_rate, sample_ratio);
                    for frame in 0..input_frames {
                        if !voice.finished {
                            let (l, r) =
                                read_voice_sample(sample, voice, &rt, sample_rate, sample_ratio);
                            voice.stretch_input[frame * 2] = l;
                            voice.stretch_input[frame * 2 + 1] = r;
                            let finished = Self::advance_source(
                                &mut voice.position,
                                &mut voice.ping_dir,
                                sample_ratio,
                                voice.bounds,
                                loop_xfade,
                                &rt,
                            );
                            if finished {
                                voice.finished = true;
                                // Flush the Stretch engine for a sample budget tied to its window
                                // instead of a fixed number of blocks (which truncated the tail
                                // at small host block sizes).
                                voice.tail_output_frames = voice
                                    .stretch
                                    .output_latency()
                                    .saturating_mul(2)
                                    .max(8192);
                                for rest in frame + 1..input_frames {
                                    voice.stretch_input[rest * 2] = 0.0;
                                    voice.stretch_input[rest * 2 + 1] = 0.0;
                                }
                                break;
                            }
                        }
                    }
                    if tail {
                        for slot in voice.stretch_input[..input_frames * 2].iter_mut() {
                            *slot = 0.0;
                        }
                    }
                    if voice.current_key != voice.target_key {
                        voice.current_key +=
                            (voice.target_key - voice.current_key) * seg_glide_coeff;
                        if (voice.target_key - voice.current_key).abs() < 0.0001 {
                            voice.current_key = voice.target_key;
                        }
                    }
                    if voice.velocity != voice.target_velocity {
                        voice.velocity +=
                            (voice.target_velocity - voice.velocity) * seg_velocity_coeff;
                        if (voice.target_velocity - voice.velocity).abs() < 0.0001 {
                            voice.velocity = voice.target_velocity;
                        }
                    }
                    let semis = voice.current_key - rt.root
                        + rt.pitch_semis
                        + rt.finetune_semis
                        + pitch_bend;
                    voice
                        .stretch
                        .set_transpose_factor_semitones(semis, None);
                    let process_input = input_frames.max(1);
                    voice
                        .stretch
                        .process(
                            &voice.stretch_input[..process_input * 2],
                            &mut voice.stretch_output[..seg_len * 2],
                        );
                    let base_gain = rt.level * voice.velocity;
                    let mut adsr_silent = false;
                    for frame in 0..seg_len {
                        if voice.releasing {
                            voice.release_gain = (voice.release_gain - release_step).max(0.0);
                        }
                        if rt.adsr {
                            // Advance the envelope per output sample so short releases stay
                            // smooth even though the stretch engine renders whole segments.
                            advance_adsr(voice, adsr_runtime, sample_rate_f32, 1.0);
                            if voice.adsr_level <= 0.0 {
                                adsr_silent = true;
                                break;
                            }
                        }
                        let fade = voice.release_gain;
                        let gain = base_gain * voice.adsr_level;
                        let l = voice.stretch_output[frame * 2] * gain * fade * rt.pan_left;
                        let r =
                            voice.stretch_output[frame * 2 + 1] * gain * fade * rt.pan_right;
                        if let Some(slot) = left_part.get_mut(frame) {
                            *slot = module_sanitize(*slot + l);
                        }
                        if let Some(buffer) = right_part.as_deref_mut() {
                            if let Some(slot) = buffer.get_mut(frame) {
                                *slot = module_sanitize(*slot + r);
                            }
                        }
                    }
                    if adsr_silent {
                        voice.active = false;
                        continue;
                    }
                    if voice.finished && !voice.releasing {
                        voice.tail_output_frames =
                            voice.tail_output_frames.saturating_sub(seg_len);
                        if voice.tail_output_frames == 0 {
                            voice.active = false;
                        }
                    }
                    if voice.releasing && voice.release_gain <= 0.0 {
                        voice.active = false;
                    }
                }
                seg_start = seg_end;
            }
            // Events at or past the end of the block still update voice state for the next block
            // (matching the previous all-events-first behaviour without quantizing this block).
            while event_index < events.len() {
                self.handle_event(events[event_index], &rt);
                event_index += 1;
            }
            let mut newest_age = 0u64;
            let mut last_phase = 0.0f32;
            for voice in &self.voices {
                if voice.active && voice.age >= newest_age {
                    newest_age = voice.age;
                    let frames = self
                        .samples
                        .get(voice.sample_index)
                        .map(|sample| sample.frames())
                        .unwrap_or(0);
                    if frames > 0 {
                        last_phase =
                            (voice.position as f32 / frames as f32).clamp(0.0, 1.0);
                    }
                }
            }
            self.control.set_phase(last_phase);
        } else {
            let mut event_index = 0usize;
            let mut last_phase = 0.0f32;
            for index in 0..n {
                while event_index < events.len() && events[event_index].offset() as usize <= index {
                    self.handle_event(events[event_index], &rt);
                    event_index += 1;
                }
                let mut out_left = 0.0f32;
                let mut out_right = 0.0f32;
                let mut newest_age = 0u64;
                for voice in &mut self.voices {
                    if !voice.active {
                        continue;
                    }
                    let Some(sample) = self.samples.get(voice.sample_index) else {
                        voice.active = false;
                        continue;
                    };
                    if voice.releasing {
                        voice.release_gain = (voice.release_gain - release_step).max(0.0);
                        if voice.release_gain <= 0.0 {
                            voice.active = false;
                            continue;
                        }
                    }
                    if voice.current_key != voice.target_key {
                        voice.current_key +=
                            (voice.target_key - voice.current_key) * glide_coeff;
                        if (voice.target_key - voice.current_key).abs() < 0.0001 {
                            voice.current_key = voice.target_key;
                        }
                    }
                    let semis = voice.current_key - rt.root
                        + rt.pitch_semis
                        + rt.finetune_semis
                        + self.pitch_bend * 2.0;
                    let semis_ratio = 2.0f32.powf(semis / 12.0);
                    let sample_ratio = sample.sample_rate() / sample_rate;
                    let step = f64::from(semis_ratio * rt.varispeed) * sample_ratio;
                    if rt.adsr {
                        advance_adsr(voice, adsr_runtime, sample_rate_f32, 1.0);
                        if voice.adsr_level <= 0.0 {
                            voice.active = false;
                            continue;
                        }
                    }
                    if voice.velocity != voice.target_velocity {
                        voice.velocity +=
                            (voice.target_velocity - voice.velocity) * velocity_coeff;
                        if (voice.target_velocity - voice.velocity).abs() < 0.0001 {
                            voice.velocity = voice.target_velocity;
                        }
                    }
                    let (l, r) = read_voice_sample(sample, voice, &rt, sample_rate, step);
                    let gain = rt.level
                        * voice.velocity
                        * voice.release_gain
                        * voice.adsr_level;
                    out_left += l * gain * rt.pan_left;
                    out_right += r * gain * rt.pan_right;
                    if voice.age >= newest_age {
                        newest_age = voice.age;
                        let frames = sample.frames();
                        if frames > 0 {
                            last_phase =
                                (voice.position as f32 / frames as f32).clamp(0.0, 1.0);
                        }
                    }
                    let loop_xfade = crossfade_source_frames(&rt, sample_rate, step);
                    let finished = Self::advance_source(
                        &mut voice.position,
                        &mut voice.ping_dir,
                        step,
                        voice.bounds,
                        loop_xfade,
                        &rt,
                    );
                    if finished {
                        voice.active = false;
                    }
                }
                if let Some(slot) = left.get_mut(index) {
                    *slot = module_sanitize(out_left);
                }
                if let Some(buffer) = right.as_deref_mut() {
                    if let Some(slot) = buffer.get_mut(index) {
                        *slot = module_sanitize(out_right);
                    }
                }
            }
            self.control.set_phase(last_phase);
        }
        true
    }

    fn all_notes_off(&mut self) {
        self.panic();
        // Keep the mono free-running voice stopped until the next NoteOn after a panic/stop.
        self.mono_started = true;
        self.mono_note_started = false;
        self.mono_held_len = 0;
        self.pitch_bend = 0.0;
    }
}

// ---------------------------------------------------------------------------------------------
// Granular synth (realtime micro-grain cloud with scan, loop region, phase alignment and
// stochastic randomization)
// ---------------------------------------------------------------------------------------------

const GRANULAR_MAX_GRAINS: usize = 192;
/// Maximum simultaneous MIDI notes of the granular synth (oldest note stolen beyond).
const GRANULAR_MAX_NOTES: usize = 8;
/// Hard upper bound for one grain length (seconds).
const GRANULAR_MAX_GRAIN_SECONDS: f32 = 1.0;
const GRANULAR_ENV_ATTACK: u8 = 1;
const GRANULAR_ENV_DECAY: u8 = 2;
const GRANULAR_ENV_SUSTAIN: u8 = 3;
const GRANULAR_ENV_RELEASE: u8 = 4;

/// Musical length in quarter-note beats of one Grain sync mode (0 = Free / Hz).
fn granular_sync_beats(mode: usize) -> Option<f32> {
    match mode {
        1 => Some(4.0),   // 1/1
        2 => Some(2.0),   // 1/2
        3 => Some(1.0),   // 1/4
        4 => Some(0.5),   // 1/8
        5 => Some(0.25),  // 1/16
        6 => Some(0.125), // 1/32
        7 => Some(1.0 / 3.0),
        8 => Some(1.0 / 6.0),
        _ => None,
    }
}

/// Tempo-synced grid rate (Hz) of the selected Grain sync mode, or None in Free mode.
fn granular_sync_grid_hz(mode: usize, tempo_bpm: f64) -> Option<f32> {
    let beats = granular_sync_beats(mode)?;
    let tempo = if tempo_bpm.is_finite() && tempo_bpm > 0.0 {
        tempo_bpm.clamp(1.0, 999.0) as f32
    } else {
        120.0
    };
    Some(((tempo / 60.0) / beats.max(0.001)).clamp(0.01, 500.0))
}

#[derive(Clone, Copy)]
struct GranularGrain {
    active: bool,
    position: f32,
    increment: f32,
    length: f32,
    progress: f32,
    gain_left: f32,
    gain_right: f32,
    amplitude: f32,
    note_slot: u8,
    note_age: u64,
}

impl GranularGrain {
    const SILENT: Self = Self {
        active: false,
        position: 0.0,
        increment: 0.0,
        length: 0.0,
        progress: 0.0,
        gain_left: 0.0,
        gain_right: 0.0,
        amplitude: 0.0,
        note_slot: 0,
        note_age: 0,
    };
}

/// One MIDI note of the granular synth. Held notes spawn grains at the effective grain rate and
/// with a pitch offset relative to Root note; releasing a note stops spawning and the grains
/// already running fade out through their Hann window (no click, no allocation).
#[derive(Clone, Copy)]
struct GranularNote {
    active: bool,
    held: bool,
    key: u8,
    channel: u8,
    velocity: f32,
    age: u64,
    spawn_accum: f32,
    warm_started: bool,
    envelope_level: f32,
    envelope_stage: u8,
    release_step: f32,
}

impl GranularNote {
    const IDLE: Self = Self {
        active: false,
        held: false,
        key: 60,
        channel: 0,
        velocity: 0.0,
        age: 0,
        spawn_accum: 0.0,
        warm_started: false,
        envelope_level: 0.0,
        envelope_stage: 0,
        release_step: 0.0,
    };
}

#[derive(Clone, Copy)]
struct GranularRuntime {
    size_sec: f32,
    spawn_rate_hz: f32,
    sync_grid_hz: Option<f32>,
    sync_beats: Option<f32>,
    attack_step: f32,
    decay_step: f32,
    release_samples: f32,
    sustain: f32,
    position_scatter: f32,
    pitch_semis: f32,
    pitch_scatter: f32,
    reverse_chance: f32,
    stereo_scatter: f32,
    pan: f32,
    level: f32,
    root_note: f32,
    phase_align: bool,
    region_start: usize,
    region_frames: usize,
    velocity_sensitivity: f32,
    width: f32,
}

/// Advances the per-note amplitude ADSR envelope by one output sample. Release starts when the
/// note is no longer held; the note stays active until the release ramp reaches silence so its
/// grains can keep sounding during the release.
fn advance_granular_envelope(note: &mut GranularNote, rt: &GranularRuntime) {
    if !note.active {
        return;
    }
    if !note.held && note.envelope_stage != GRANULAR_ENV_RELEASE && note.envelope_stage != 0 {
        note.envelope_stage = GRANULAR_ENV_RELEASE;
        note.release_step = note.envelope_level / rt.release_samples;
    }
    match note.envelope_stage {
        GRANULAR_ENV_ATTACK => {
            note.envelope_level += rt.attack_step;
            if note.envelope_level >= 1.0 {
                note.envelope_level = 1.0;
                note.envelope_stage = GRANULAR_ENV_DECAY;
            }
        }
        GRANULAR_ENV_DECAY => {
            note.envelope_level -= rt.decay_step;
            if note.envelope_level <= rt.sustain {
                note.envelope_level = rt.sustain;
                note.envelope_stage = GRANULAR_ENV_SUSTAIN;
            }
        }
        GRANULAR_ENV_SUSTAIN => {
            note.envelope_level += (rt.sustain - note.envelope_level) * 0.005;
            if (rt.sustain - note.envelope_level).abs() < 1e-4 {
                note.envelope_level = rt.sustain;
            }
        }
        GRANULAR_ENV_RELEASE => {
            note.envelope_level -= note.release_step;
            if note.envelope_level <= 0.0 {
                note.envelope_level = 0.0;
                note.active = false;
                note.held = false;
                note.envelope_stage = 0;
                note.release_step = 0.0;
            }
        }
        _ => {}
    }
}

struct GranularModule {
    control: Arc<ModuleControl>,
    sample: Arc<SampleBuffer>,
    sample_rate: f64,
    max_block_size: usize,
    grains: [GranularGrain; GRANULAR_MAX_GRAINS],
    notes: [GranularNote; GRANULAR_MAX_NOTES],
    next_age: u64,
    pitch_bend: f32,
    scan_offset: f32,
    sync_phase: f32,
    rng: u64,
    recorder: Arc<RecorderBuffer>,
}

impl GranularModule {
    fn new(control: Arc<ModuleControl>) -> Self {
        let sample = load_preview_sample(&control);
        let recorder = Arc::new(RecorderBuffer::new(48_000.0));
        Self {
            control,
            sample,
            sample_rate: 48_000.0,
            max_block_size: 2048,
            grains: [GranularGrain::SILENT; GRANULAR_MAX_GRAINS],
            notes: [GranularNote::IDLE; GRANULAR_MAX_NOTES],
            next_age: 1,
            pitch_bend: 0.0,
            scan_offset: 0.0,
            sync_phase: 0.0,
            rng: 0x2545_F491_4F6C_DD1D,
            recorder,
        }
    }

    fn random_unit(&mut self) -> f32 {
        self.rng = self
            .rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.rng >> 40) as u32) as f32 / (1u32 << 24) as f32
    }

    fn note_on(&mut self, channel: u8, key: u8, velocity: f32) {
        let channel = channel & 0x0F;
        let velocity = if velocity.is_finite() {
            velocity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if velocity <= 0.0 {
            self.note_off(channel, key);
            return;
        }
        let existing = self
            .notes
            .iter()
            .position(|note| note.active && note.key == key && note.channel == channel);
        let slot = if let Some(index) = existing {
            index
        } else if let Some(index) = self.notes.iter().position(|note| !note.active) {
            index
        } else {
            self.notes
                .iter()
                .enumerate()
                .min_by_key(|(_, note)| note.age)
                .map(|(index, _)| index)
                .unwrap_or(0)
        };
        let age = existing
            .map(|index| self.notes[index].age)
            .unwrap_or(self.next_age);
        let start_level = existing
            .map(|index| self.notes[index].envelope_level)
            .unwrap_or(0.0);
        if existing.is_none() {
            self.next_age = self.next_age.wrapping_add(1);
        }
        self.notes[slot] = GranularNote {
            active: true,
            held: true,
            key,
            channel,
            velocity,
            age,
            // First grain is spawned immediately on the note-on sample.
            spawn_accum: 1.0,
            warm_started: false,
            envelope_level: start_level.clamp(0.0, 1.0),
            envelope_stage: GRANULAR_ENV_ATTACK,
            release_step: 0.0,
        };
    }

    fn note_off(&mut self, channel: u8, key: u8) {
        let channel = channel & 0x0F;
        for note in &mut self.notes {
            if note.active && note.held && note.key == key && note.channel == channel {
                // Keep spawning grains during the amplitude release stage; only stop spawning
                // once the envelope reaches silence and marks the note inactive.
                note.held = false;
            }
        }
    }

    fn handle_event(&mut self, event: MidiEvent) {
        match event {
            MidiEvent::NoteOn {
                channel,
                key,
                velocity,
                ..
            } if velocity > 0.0 => self.note_on(channel, key, velocity),
            MidiEvent::NoteOn {
                channel, key, ..
            }
            | MidiEvent::NoteOff {
                channel, key, ..
            } => self.note_off(channel, key),
            MidiEvent::PitchBend { value, .. } => {
                self.pitch_bend =
                    ((f32::from(value.min(16_383)) - 8192.0) / 8192.0).clamp(-1.0, 1.0);
            }
            MidiEvent::ControlChange {
                controller: 120 | 123,
                ..
            } => self.all_notes_off(),
            _ => {}
        }
    }

    fn spawn_grain(
        &mut self,
        note_slot: usize,
        rt: &GranularRuntime,
        base_position: f32,
        progress_fraction: f32,
    ) {
        if rt.region_frames == 0 {
            return;
        }
        let note = self.notes[note_slot];
        if !note.active || (!note.held && note.envelope_stage != GRANULAR_ENV_RELEASE) {
            return;
        }
        let sample_rate = self.sample_rate as f32;
        let region_frames = rt.region_frames as f32;
        let r_pos = self.random_unit();
        let r_pitch = self.random_unit();
        let r_pan = self.random_unit();
        let r_reverse = self.random_unit();
        let length = (rt.size_sec.clamp(0.001, GRANULAR_MAX_GRAIN_SECONDS) * sample_rate)
            .max(16.0);
        let mut center = base_position * region_frames
            + rt.position_scatter * region_frames * 0.5 * (r_pos * 2.0 - 1.0);
        if rt.phase_align {
            // Align grain start phases to the fundamental cycle of the declared root note.
            let root_hz = 440.0 * 2.0f32.powf((rt.root_note - 69.0) / 12.0);
            let cycle_frames =
                (self.sample.sample_rate() as f32 / root_hz.max(1.0)).max(1.0);
            center = (center / cycle_frames).round() * cycle_frames;
        }
        let direction = if r_reverse < rt.reverse_chance {
            -1.0
        } else {
            1.0
        };
        let note_semis = f32::from(note.key) - rt.root_note;
        let semis = note_semis
            + rt.pitch_semis
            + self.pitch_bend * 2.0
            + rt.pitch_scatter * (r_pitch * 2.0 - 1.0);
        let source_ratio = (self.sample.sample_rate() / self.sample_rate) as f32;
        let increment = direction * source_ratio * 2.0f32.powf(semis / 12.0);
        let progress_fraction = progress_fraction.clamp(0.0, 0.999);
        let progress = progress_fraction * length;
        let position = (center - 0.5 * length * increment + progress * increment)
            .rem_euclid(region_frames);
        let pan = (rt.pan + rt.stereo_scatter * (r_pan * 2.0 - 1.0)).clamp(-1.0, 1.0);
        let angle = (pan + 1.0) * std::f32::consts::FRAC_PI_4;
        let overlap = (rt.spawn_rate_hz * rt.size_sec).max(1.0);
        let active_notes = self
            .notes
            .iter()
            .filter(|note| note.active)
            .count()
            .max(1) as f32;
        let velocity_gain = 1.0 - rt.velocity_sensitivity * (1.0 - note.velocity);
        let amplitude = 0.8 * rt.level * velocity_gain / (overlap * active_notes).sqrt();
        let slot = self
            .grains
            .iter()
            .position(|grain| !grain.active)
            .unwrap_or_else(|| {
                self.grains
                    .iter()
                    .enumerate()
                    .max_by(|(_, left), (_, right)| {
                        let left_remaining = 1.0 - left.progress / left.length.max(1.0);
                        let right_remaining = 1.0 - right.progress / right.length.max(1.0);
                        left_remaining.total_cmp(&right_remaining)
                    })
                    .map(|(index, _)| index)
                    .unwrap_or(0)
            });
        self.grains[slot] = GranularGrain {
            active: true,
            position,
            increment,
            length,
            progress,
            gain_left: angle.cos(),
            gain_right: angle.sin(),
            amplitude,
            note_slot: note_slot as u8,
            note_age: note.age,
        };
    }
}

impl BuiltinModule for GranularModule {
    fn kind(&self) -> ModuleKind {
        ModuleKind::Granular
    }

    fn control(&self) -> Arc<ModuleControl> {
        Arc::clone(&self.control)
    }

    fn state(&self) -> ModuleState {
        self.control.state()
    }

    fn set_state(&mut self, state: &ModuleState) -> bool {
        self.control.set_state(state)
    }

    fn configure(&mut self, sample_rate: f64, max_block_size: usize) -> Result<()> {
        validate_configure(sample_rate, max_block_size)?;
        self.sample_rate = sample_rate;
        self.max_block_size = max_block_size;
        self.grains = [GranularGrain::SILENT; GRANULAR_MAX_GRAINS];
        self.notes = [GranularNote::IDLE; GRANULAR_MAX_NOTES];
        self.next_age = 1;
        self.pitch_bend = 0.0;
        self.scan_offset = 0.0;
        self.sync_phase = 0.0;
        self.recorder = configure_module_recorder(&self.control, sample_rate);
        self.control.set_phase(0.0);
        Ok(())
    }

    fn process(&mut self, context: &mut ModuleProcessContext<'_, '_, '_, '_, '_>) -> bool {
        let n = context.num_samples;
        if n == 0 {
            return true;
        }
        if !context.sample_rate.is_finite()
            || context.sample_rate <= 0.0
            || context.parameters.len() < GRANULAR_PARAMS.len()
            || n > self.max_block_size
        {
            return false;
        }
        let sample_rate_f32 = context.sample_rate as f32;
        let granular_plain = |id: ParamId| -> f32 {
            module_parameter_plain(ModuleKind::Granular, id, param(context.parameters, id)) as f32
        };
        let size_sec = (granular_plain(1) / 1000.0).clamp(0.001, GRANULAR_MAX_GRAIN_SECONDS);
        let grain_rate_hz = granular_plain(2).max(0.01);
        let position = (granular_plain(3) / 100.0).clamp(0.0, 1.0);
        let scan_speed = granular_plain(4);
        let phase_align = param(context.parameters, 5) >= 0.5;
        let pitch_semis = granular_plain(6);
        let reverse_chance = (granular_plain(7) / 100.0).clamp(0.0, 1.0);
        let position_scatter = (granular_plain(8) / 100.0).clamp(0.0, 1.0);
        let warm_start = param(context.parameters, 9) >= 0.5;
        let pitch_scatter = granular_plain(10).max(0.0);
        let stereo_scatter = (granular_plain(11) / 100.0).clamp(0.0, 1.0);
        let pan = granular_plain(12).clamp(-1.0, 1.0);
        let level = (granular_plain(13) / 100.0).clamp(0.0, 1.0);
        let root_note = granular_plain(14).clamp(0.0, 127.0);
        let loop_start = (granular_plain(15) / 100.0).clamp(0.0, 1.0);
        let loop_end = (granular_plain(16) / 100.0).clamp(0.0, 1.0);
        let grain_sync_mode = granular_plain(17).round().max(0.0) as usize;
        let sync_grid_hz = granular_sync_grid_hz(grain_sync_mode, context.transport.tempo);
        let sync_beats = granular_sync_beats(grain_sync_mode);
        let spawn_rate_hz = sync_grid_hz.unwrap_or(grain_rate_hz);
        let velocity_sensitivity = (granular_plain(18) / 100.0).clamp(0.0, 1.0);
        let width = (granular_plain(19) / 100.0).clamp(0.0, 2.0);
        let amp_attack_sec = (granular_plain(20) / 1000.0).clamp(0.001, 5.0);
        let amp_decay_sec = (granular_plain(21) / 1000.0).clamp(0.001, 5.0);
        let amp_sustain = (granular_plain(22) / 100.0).clamp(0.0, 1.0);
        let amp_release_sec = (granular_plain(23) / 1000.0).clamp(0.001, 5.0);
        let recording = self.control.recording_enabled();
        record_module_input(&self.recorder, recording, context);

        let total_frames = self.sample.frames();
        let (region_start, region_frames) = if total_frames == 0 {
            (0usize, 0usize)
        } else if (loop_end - loop_start).abs() < 1e-6 {
            // Equal loop points mean the whole sample (instead of collapsing to one frame).
            (0usize, total_frames)
        } else {
            let (a, b) = if loop_start <= loop_end {
                (loop_start, loop_end)
            } else {
                (loop_end, loop_start)
            };
            let start = ((a * total_frames as f32).floor() as usize).min(total_frames - 1);
            let end = ((b * total_frames as f32).ceil() as usize)
                .clamp((start + 1).min(total_frames), total_frames);
            (start, end.saturating_sub(start).max(1))
        };

        let Some(output_bus) = context.outputs.first_mut() else {
            return true;
        };
        let mut channel_iter = output_bus.channels.iter_mut();
        let Some(left_slice) = channel_iter.next() else {
            return true;
        };
        let right_slice = channel_iter.next();
        let left_len = n.min(left_slice.len());
        let left = &mut left_slice[..left_len];
        let right_len = right_slice.as_ref().map(|slice| n.min(slice.len())).unwrap_or(0);
        let mut right = right_slice.map(|slice| &mut slice[..right_len]);

        if scan_speed != 0.0 {
            self.scan_offset =
                (self.scan_offset + scan_speed * n as f32 / sample_rate_f32).rem_euclid(1.0);
        }
        let base_position = (position + self.scan_offset).rem_euclid(1.0);
        let displayed_phase = if total_frames > 0 {
            (region_start as f32 + base_position * region_frames as f32) / total_frames as f32
        } else {
            0.0
        };
        self.control.set_phase(displayed_phase.clamp(0.0, 1.0));
        let events: &[MidiEvent] = context
            .midi_in
            .first()
            .map(|buffer| buffer.as_slice())
            .unwrap_or(&[]);
        let attack_step = 1.0 / (amp_attack_sec.max(0.001) * sample_rate_f32).max(1.0);
        let decay_step = (1.0 - amp_sustain).max(0.0)
            / (amp_decay_sec.max(0.001) * sample_rate_f32).max(1.0);
        let release_samples = (amp_release_sec.max(0.001) * sample_rate_f32).max(1.0);
        let rt = GranularRuntime {
            size_sec,
            spawn_rate_hz,
            sync_grid_hz,
            sync_beats,
            attack_step,
            decay_step,
            release_samples,
            sustain: amp_sustain,
            position_scatter,
            pitch_semis,
            pitch_scatter,
            reverse_chance,
            stereo_scatter,
            pan,
            level,
            root_note,
            phase_align,
            region_start,
            region_frames,
            velocity_sensitivity,
            width,
        };
        // In sync mode grain spawning is driven only by the transport-aligned grid triggers;
        // in Free mode by the Hz grain rate.
        let spawn_increment = if rt.sync_grid_hz.is_some() {
            0.0
        } else {
            grain_rate_hz / sample_rate_f32
        };
        if rt.sync_grid_hz.is_some() {
            // Anchor the grid phase on the DAW transport position at the start of each block so
            // triggers stay aligned across seeks/tempo changes and stop when transport is idle.
            self.sync_phase = if context.transport.playing {
                rt.sync_beats
                    .map(|beats| {
                        (context.transport.pos_beats / f64::from(beats.max(0.001)))
                            .rem_euclid(1.0) as f32
                    })
                    .unwrap_or(0.0)
            } else {
                0.0
            };
        }
        let mut event_index = 0usize;
        for index in 0..n {
            while event_index < events.len() && events[event_index].offset() as usize <= index {
                self.handle_event(events[event_index]);
                event_index += 1;
            }
            for note in &mut self.notes {
                if note.active {
                    advance_granular_envelope(note, &rt);
                }
            }
            let sync_trigger = if let Some(grid_hz) = rt.sync_grid_hz {
                if context.transport.playing {
                    self.sync_phase += grid_hz / sample_rate_f32;
                    if self.sync_phase >= 1.0 {
                        self.sync_phase -= self.sync_phase.floor();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            // Every held MIDI note drives its own grain stream at the effective grain rate,
            // pitched relative to Root note by its note number.
            for note_slot in 0..GRANULAR_MAX_NOTES {
                let note = self.notes[note_slot];
                if !note.active {
                    continue;
                }
                let releasing = note.envelope_stage == GRANULAR_ENV_RELEASE;
                if !note.held && !releasing {
                    continue;
                }
                if note.held && !note.warm_started {
                    self.notes[note_slot].warm_started = true;
                    if warm_start && rt.region_frames > 0 {
                        let overlap = (rt.spawn_rate_hz * rt.size_sec).max(1.0);
                        let count = overlap.ceil().clamp(1.0, 16.0) as usize;
                        for warm in 0..count {
                            let fraction = (warm as f32 + 0.5) / count as f32;
                            self.spawn_grain(note_slot, &rt, base_position, fraction);
                        }
                        self.notes[note_slot].spawn_accum = 0.0;
                        continue;
                    }
                }
                if sync_trigger {
                    self.notes[note_slot].spawn_accum = self.notes[note_slot].spawn_accum.max(1.0);
                }
                self.notes[note_slot].spawn_accum += spawn_increment;
                let accum = self.notes[note_slot].spawn_accum;
                if accum >= 1.0 {
                    let spawns = (accum.floor() as usize).min(4);
                    self.notes[note_slot].spawn_accum = accum - spawns as f32;
                    if rt.region_frames > 0 {
                        for _ in 0..spawns {
                            self.spawn_grain(note_slot, &rt, base_position, 0.0);
                        }
                    }
                }
            }
            let mut out_left = 0.0f32;
            let mut out_right = 0.0f32;
            if rt.region_frames > 0 {
                for grain in &mut self.grains {
                    if !grain.active {
                        continue;
                    }
                    if grain.progress >= grain.length {
                        grain.active = false;
                        continue;
                    }
                    let note_env = match self.notes.get(grain.note_slot as usize) {
                        Some(note) if note.active && note.age == grain.note_age => {
                            note.envelope_level
                        }
                        _ => {
                            grain.active = false;
                            continue;
                        }
                    };
                    let t = grain.progress / grain.length;
                    let window = 0.5 * (1.0 - (std::f32::consts::TAU * t).cos());
                    let l = self.sample.sample_region_wrapped(
                        0,
                        rt.region_start,
                        rt.region_frames,
                        f64::from(grain.position),
                    );
                    let r = self.sample.sample_region_wrapped(
                        1,
                        rt.region_start,
                        rt.region_frames,
                        f64::from(grain.position),
                    );
                    let amp = window * grain.amplitude * note_env;
                    out_left += l * amp * grain.gain_left;
                    out_right += r * amp * grain.gain_right;
                    grain.progress += 1.0;
                    grain.position =
                        (grain.position + grain.increment).rem_euclid(rt.region_frames as f32);
                }
            }
            if right.is_some() && (rt.width - 1.0).abs() > 1e-6 {
                let mid = 0.5 * (out_left + out_right);
                let side = 0.5 * (out_left - out_right) * rt.width;
                out_left = mid + side;
                out_right = mid - side;
            }
            if let Some(slot) = left.get_mut(index) {
                *slot = module_sanitize(out_left);
            }
            if let Some(buffer) = right.as_deref_mut() {
                if let Some(slot) = buffer.get_mut(index) {
                    *slot = module_sanitize(out_right);
                }
            }
        }
        true
    }

    fn all_notes_off(&mut self) {
        self.grains = [GranularGrain::SILENT; GRANULAR_MAX_GRAINS];
        self.notes = [GranularNote::IDLE; GRANULAR_MAX_NOTES];
        self.pitch_bend = 0.0;
        self.scan_offset = 0.0;
        self.sync_phase = 0.0;
    }
}

impl MidiEvent {
    /// Returns the same event with a new normalized velocity (no-op for events without velocity).
    pub fn with_velocity(mut self, new_velocity: f32) -> Self {
        let velocity = if new_velocity.is_finite() {
            new_velocity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        match &mut self {
            MidiEvent::NoteOn { velocity: slot, .. } | MidiEvent::NoteOff { velocity: slot, .. } => {
                *slot = velocity
            }
            _ => {}
        }
        self
    }
}

/// Creates a built-in module processor backed by the shared `control` block. The caller must call
/// [`BuiltinModule::configure`] before processing.
pub fn create_builtin_module(
    kind: ModuleKind,
    control: Arc<ModuleControl>,
) -> Box<dyn BuiltinModule> {
    match kind {
        ModuleKind::Lfo => Box::new(LfoModule::new(control)),
        ModuleKind::Envelope => Box::new(EnvelopeModule::new(control)),
        ModuleKind::StepSequencer => Box::new(StepSequencerModule::new(control)),
        ModuleKind::AudioSidechain => Box::new(AudioSidechainModule::new(control)),
        ModuleKind::Filter => Box::new(FilterModule::new(control)),
        ModuleKind::Utility => Box::new(UtilityModule::new(control)),
        ModuleKind::MidSideSplitter => Box::new(MidSideSplitterModule::new(control)),
        ModuleKind::MidiChannelSelector => Box::new(MidiChannelSelectorModule::new(control)),
        ModuleKind::MidiSplitter => Box::new(MidiSplitterModule::new(control)),
        ModuleKind::MidiTransposeVelocity => Box::new(MidiTransposeVelocityModule::new(control)),
        ModuleKind::Arp => Box::new(ArpModule::new(control)),
        ModuleKind::Wavetable => Box::new(WavetableModule::new(control)),
        ModuleKind::Oscillator => Box::new(OscillatorModule::new(control)),
        ModuleKind::FmSynth => Box::new(FmSynthModule::new(control)),
        ModuleKind::Sampler => Box::new(SamplerModule::new(control)),
        ModuleKind::Granular => Box::new(GranularModule::new(control)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control_and_module(kind: ModuleKind) -> (Arc<ModuleControl>, Box<dyn BuiltinModule>) {
        let state = ModuleState::default_for(kind);
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(kind, Arc::clone(&control));
        module.configure(48_000.0, 2048).expect("configure");
        (control, module)
    }

    fn process_midi_no_audio(
        module: &mut dyn BuiltinModule,
        params: &[f32],
        midi_in: &[Vec<MidiEvent>],
        midi_out: &mut [Vec<MidiEvent>],
        num_samples: usize,
    ) -> bool {
        let mut outputs: [AudioOutputBus<'_>; 0] = [];
        let mut context = ModuleProcessContext {
            transport: TransportState::default(),
            sample_rate: 48_000.0,
            num_samples,
            parameters: params,
            inputs: &[],
            outputs: &mut outputs,
            midi_in,
            midi_out,
        };
        module.process(&mut context)
    }

    #[test]
    fn lfo_synced_quarter_note_at_120_bpm_has_half_second_period() {
        let (control, mut lfo) = control_and_module(ModuleKind::Lfo);
        let mut params = ModuleState::default_for(ModuleKind::Lfo).params;
        params[0] = 0.0; // sine
        params[1] = 1.0; // sync
        params[3] = 0.0; // 1/4
        params[5] = 1.0; // full depth
        params[6] = 0.5; // centered polarity
        // 0.5 s at 48 kHz = 24000 samples. Process 32-sample blocks and detect upward zero
        // crossings of the centered output (normalized 0.5 centre).
        let transport = TransportState {
            tempo: 120.0,
            ..TransportState::default()
        };
        let mut crossings = Vec::new();
        let mut previous = control.modulation();
        let block = 32usize;
        let total = 96_000usize; // 2 seconds: four full periods
        let mut sample_index = 0usize;
        while sample_index < total {
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let midi_in: &[Vec<MidiEvent>] = &[];
            let midi_out: &mut [Vec<MidiEvent>] = &mut [];
            let mut context = ModuleProcessContext {
                transport,
                sample_rate: 48_000.0,
                num_samples: block,
                parameters: &params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out,
            };
            assert!(lfo.process(&mut context));
            let value = control.modulation();
            if previous < 0.5 && value >= 0.5 {
                crossings.push(sample_index + block);
            }
            previous = value;
            sample_index += block;
        }
        assert!(crossings.len() >= 2, "expected two periods in one second: {crossings:?}");
        let period = crossings[1] - crossings[0];
        assert!(
            (period as i64 - 24_000).abs() <= 64,
            "expected ~24000 sample period, got {period}"
        );
    }

    #[test]
    fn lfo_free_runs_at_frequency_and_retriggers_on_note_on() {
        let (control, mut lfo) = control_and_module(ModuleKind::Lfo);
        let mut params = ModuleState::default_for(ModuleKind::Lfo).params;
        let descriptor = &LFO_PARAMS[2];
        params[2] = descriptor.plain_to_normalized(4.0); // 4 Hz -> 0.25 s period
        let block = 32usize;
        let transport = TransportState::default();
        let mut crossings = Vec::new();
        let mut previous = 0.5f32;
        let mut sample_index = 0usize;
        while sample_index < 96_000 {
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let midi_in: &[Vec<MidiEvent>] = &[];
            let midi_out: &mut [Vec<MidiEvent>] = &mut [];
            let mut context = ModuleProcessContext {
                transport,
                sample_rate: 48_000.0,
                num_samples: block,
                parameters: &params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out,
            };
            assert!(lfo.process(&mut context));
            let value = control.modulation();
            if previous < 0.5 && value >= 0.5 {
                crossings.push(sample_index + block);
            }
            previous = value;
            sample_index += block;
        }
        assert!(crossings.len() >= 4, "4 Hz should give ~4 periods: {crossings:?}");
        let period = crossings[1] - crossings[0];
        assert!((period as i64 - 12_000).abs() <= 64, "period {period}");

        // Retrigger on note-on resets the phase to the start phase.
        params[7] = 1.0;
        let midi_in = [vec![MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 60,
            velocity: 0.8,
            note_id: None,
        }]];
        let mut outputs: [AudioOutputBus<'_>; 0] = [];
        let midi_out: &mut [Vec<MidiEvent>] = &mut [];
        let mut context = ModuleProcessContext {
            transport,
            sample_rate: 48_000.0,
            num_samples: block,
            parameters: &params,
            inputs: &[],
            outputs: &mut outputs,
            midi_in: &midi_in,
            midi_out,
        };
        assert!(lfo.process(&mut context));
        assert!((control.modulation() - 0.5).abs() < 0.05, "sine starts at centre");
    }

    #[test]
    fn lfo_divisions_include_32nd_64th_dotted_and_triplet_variants() {
        let expected = [
            (13usize, 0.125_f64),    // 1/32
            (14, 0.0625),            // 1/64
            (15, 0.1875),            // 1/32.
            (16, 0.09375),           // 1/64.
            (17, 1.0 / 12.0),        // 1/32T
            (18, 1.0 / 24.0),        // 1/64T
        ];
        for (index, beats) in expected {
            assert!(
                (LFO_DIVISION_BEATS[index] - beats).abs() < 1e-12,
                "division {index} should last {beats} quarter notes"
            );
        }
    }

    #[test]
    fn lfo_extended_waveforms_include_saw_down_sample_hold_and_smooth_random() {
        let (control, mut lfo) = control_and_module(ModuleKind::Lfo);
        let mut params = ModuleState::default_for(ModuleKind::Lfo).params;
        params[5] = 1.0; // full depth
        params[6] = 0.5; // centered polarity
        params[4] = 0.25; // start phase 25%
        control.set_parameter(5, 0.25);
        let run_sample = |lfo: &mut Box<dyn BuiltinModule>, params: &[f32]| -> f32 {
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let midi_in: &[Vec<MidiEvent>] = &[];
            let mut midi_out: [Vec<MidiEvent>; 0] = [];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 1,
                parameters: params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out: &mut midi_out,
            };
            assert!(lfo.process(&mut context));
            control.modulation()
        };

        // Saw Up: -0.5 at 25% phase -> centered normalized 0.25.
        params[0] = 2.0 / 6.0;
        lfo.all_notes_off();
        let saw_up = run_sample(&mut lfo, &params);
        assert!((saw_up - 0.25).abs() < 1e-3, "saw up at 25%: {saw_up}");

        // Saw Down: +0.5 at 25% phase -> centered normalized 0.75.
        params[0] = 3.0 / 6.0;
        lfo.all_notes_off();
        let saw_down = run_sample(&mut lfo, &params);
        assert!((saw_down - 0.75).abs() < 1e-3, "saw down at 25%: {saw_down}");

        // Sample & Hold keeps the same stepped value within one cycle.
        params[0] = 5.0 / 6.0;
        lfo.all_notes_off();
        let hold_a = run_sample(&mut lfo, &params);
        control.set_parameter(5, 0.75);
        lfo.all_notes_off();
        let hold_b = run_sample(&mut lfo, &params);
        assert!(
            (hold_a - hold_b).abs() < 1e-6,
            "S&H should hold its random value across the cycle: {hold_a} vs {hold_b}"
        );

        // Smooth Random moves continuously between random targets instead of stepping.
        params[0] = 6.0 / 6.0;
        control.set_parameter(5, 0.25);
        lfo.all_notes_off();
        let smooth_a = run_sample(&mut lfo, &params);
        control.set_parameter(5, 0.75);
        lfo.all_notes_off();
        let smooth_b = run_sample(&mut lfo, &params);
        assert!(smooth_a.is_finite() && smooth_b.is_finite());
        assert!(
            (smooth_a - smooth_b).abs() > 1e-4,
            "smooth random should change continuously across phases: {smooth_a} vs {smooth_b}"
        );
    }

    #[test]
    fn envelope_attack_and_release_follow_configured_times() {
        let (control, mut envelope) = control_and_module(ModuleKind::Envelope);
        let mut params = ModuleState::default_for(ModuleKind::Envelope).params;
        params[0] = ENVELOPE_PARAMS[0].plain_to_normalized(0.1); // attack 0.1 s = 4800 samples
        params[1] = ENVELOPE_PARAMS[1].plain_to_normalized(0.05);
        params[2] = 1.0; // sustain 100%
        params[3] = ENVELOPE_PARAMS[3].plain_to_normalized(0.2); // release 0.2 s = 9600 samples
        params[4] = 0.5;
        params[5] = 0.5;
        params[6] = 0.5;
        let transport = TransportState::default();
        let process_block = |envelope: &mut Box<dyn BuiltinModule>,
                             params: &[f32],
                             midi_in: &[Vec<MidiEvent>],
                             samples: usize| {
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let midi_out: &mut [Vec<MidiEvent>] = &mut [];
            let mut context = ModuleProcessContext {
                transport,
                sample_rate: 48_000.0,
                num_samples: samples,
                parameters: params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out,
            };
            assert!(envelope.process(&mut context));
        };
        let note_on = [vec![MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 60,
            velocity: 1.0,
            note_id: None,
        }]];
        // Halfway through attack (2400 samples): about 50%.
        process_block(&mut envelope, &params, &note_on, 2400);
        let half = control.modulation();
        assert!((half - 0.5).abs() < 0.03, "half attack: {half}");
        // End of attack (another 2400 samples): reach 100%.
        process_block(&mut envelope, &params, &[], 2400);
        let full = control.modulation();
        assert!(full > 0.98, "full attack: {full}");
        // During sustain stays at 1.
        process_block(&mut envelope, &params, &[], 1000);
        assert!(control.modulation() > 0.98);
        // Note off triggers release over 0.2 s = 9600 samples.
        let note_off = [vec![MidiEvent::NoteOff {
            offset: 0,
            channel: 0,
            key: 60,
            velocity: 0.0,
            note_id: None,
        }]];
        process_block(&mut envelope, &params, &note_off, 4800);
        let releasing = control.modulation();
        assert!((releasing - 0.5).abs() < 0.03, "half release: {releasing}");
        process_block(&mut envelope, &params, &[], 4900);
        let done = control.modulation();
        assert!(done < 0.01, "released: {done}");
    }

    #[test]
    fn lowpass_filter_is_minus_three_db_at_cutoff_and_attenuates_above() {
        let (control, mut filter) = control_and_module(ModuleKind::Filter);
        let _ = control;
        let mut params = ModuleState::default_for(ModuleKind::Filter).params;
        params[0] = 0.0; // low-pass
        params[1] = FILTER_PARAMS[1].plain_to_normalized(1000.0);
        params[2] = FILTER_PARAMS[2].default_normalized; // Butterworth Q = 0.7071
        params[3] = 0.0; // 12 dB
        let sample_rate = 48_000.0f32;
        let measure = |params: &[f32], filter: &mut Box<dyn BuiltinModule>, frequency: f32| -> f32 {
            let block = 4096usize;
            let mut peak = 0.0f32;
            let mut phase = 0.0f32;
            let omega = std::f32::consts::TAU * frequency / sample_rate;
            // Warm-up blocks to settle transients/state, then measure RMS-like amplitude.
            for iteration in 0..8 {
                let input: Vec<f32> = (0..block)
                    .map(|_| {
                        phase += omega;
                        phase.sin()
                    })
                    .collect();
                let mut out_l = vec![0.0f32; block];
                let mut out_r = vec![0.0f32; block];
                let inputs_bus = [AudioInputBus {
                    channels: &[input.as_slice(), input.as_slice()],
                }];
                let mut output_channels: [&mut [f32]; 2] =
                    [out_l.as_mut_slice(), out_r.as_mut_slice()];
                let mut outputs_bus = [AudioOutputBus {
                    channels: &mut output_channels,
                }];
                let midi_in: &[Vec<MidiEvent>] = &[];
                let midi_out: &mut [Vec<MidiEvent>] = &mut [];
                let mut context = ModuleProcessContext {
                    transport: TransportState::default(),
                    sample_rate: 48_000.0,
                    num_samples: block,
                    parameters: params,
                    inputs: &inputs_bus,
                    outputs: &mut outputs_bus,
                    midi_in,
                    midi_out,
                };
                assert!(filter.process(&mut context));
                if iteration >= 4 {
                    let rms =
                        (out_l.iter().map(|v| v * v).sum::<f32>() / block as f32).sqrt();
                    peak = peak.max(rms);
                }
            }
            peak * std::f32::consts::SQRT_2 // sine RMS * sqrt(2) = amplitude
        };
        let at_cutoff = measure(&params, &mut filter, 1000.0);
        let db = 20.0 * (at_cutoff.max(1e-9)).log10();
        assert!(
            (db + 3.0).abs() < 1.0,
            "expected about -3 dB at cutoff, got {db} dB (amplitude {at_cutoff})"
        );
        let above = measure(&params, &mut filter, 5000.0);
        let above_db = 20.0 * (above.max(1e-9)).log10();
        assert!(above_db < -15.0, "5000 Hz should be attenuated: {above_db} dB");
        // 24 dB slope attenuates more than 12 dB at 5 kHz.
        params[3] = 1.0;
        let steep = measure(&params, &mut filter, 5000.0);
        let steep_db = 20.0 * (steep.max(1e-9)).log10();
        assert!(steep_db < above_db - 8.0, "24 dB slope: {steep_db} vs {above_db}");
    }

    #[test]
    fn extended_filter_models_run_stably_with_finite_bounded_output() {
        let (control, mut filter) = control_and_module(ModuleKind::Filter);
        let _ = control;
        let mut params = ModuleState::default_for(ModuleKind::Filter).params;
        params[1] = FILTER_PARAMS[1].plain_to_normalized(800.0);
        params[2] = 0.55; // resonance
        params[3] = 0.0;
        params[4] = 0.35; // drive
        params[5] = 0.55; // morph / X
        params[6] = 0.5; // spread / Y
        params[7] = 0.5; // transpose 0 semitones
        params[8] = 0.6; // mix
        params[9] = 0.0; // vowel set A-O-I-E
        params[10] = 0.0; // diode low shelf
        params[11] = 0.0; // phaser positive
        let sample_rate = 48_000.0f32;
        let block = 2048usize;
        let omega = std::f32::consts::TAU * 220.0 / sample_rate;
        for filter_type in 4..FILTER_TYPE_COUNT {
            params[0] = filter_type as f32 / (FILTER_TYPE_COUNT - 1) as f32;
            filter.configure(48_000.0, 2048).expect("configure");
            let mut phase = 0.0f32;
            let mut rms = 0.0f32;
            for iteration in 0..4 {
                let input: Vec<f32> = (0..block)
                    .map(|_| {
                        phase += omega;
                        0.6 * phase.sin()
                    })
                    .collect();
                let mut out_l = vec![0.0f32; block];
                let mut out_r = vec![0.0f32; block];
                let inputs_bus = [AudioInputBus {
                    channels: &[input.as_slice(), input.as_slice()],
                }];
                let mut output_channels: [&mut [f32]; 2] =
                    [out_l.as_mut_slice(), out_r.as_mut_slice()];
                let mut outputs_bus = [AudioOutputBus {
                    channels: &mut output_channels,
                }];
                let midi_in: &[Vec<MidiEvent>] = &[];
                let midi_out: &mut [Vec<MidiEvent>] = &mut [];
                let mut context = ModuleProcessContext {
                    transport: TransportState::default(),
                    sample_rate: 48_000.0,
                    num_samples: block,
                    parameters: &params,
                    inputs: &inputs_bus,
                    outputs: &mut outputs_bus,
                    midi_in,
                    midi_out,
                };
                assert!(
                    filter.process(&mut context),
                    "filter model {filter_type} rejected processing"
                );
                assert!(
                    out_l.iter().all(|value| value.is_finite())
                        && out_r.iter().all(|value| value.is_finite()),
                    "filter model {filter_type} produced a non-finite sample"
                );
                if iteration == 3 {
                    rms = (out_l.iter().map(|value| value * value).sum::<f32>()
                        / block as f32)
                        .sqrt();
                    assert!(
                        rms < 20.0,
                        "filter model {filter_type} output is unbounded: rms {rms}"
                    );
                }
            }
            assert!(
                rms > 1e-5,
                "filter model {filter_type} should produce audible output, got rms {rms}"
            );
        }
        // BPN morph: the notch position attenuates a tone right at cutoff more than band-pass.
        let measure_cutoff = |filter: &mut Box<dyn BuiltinModule>,
                              params: &[f32]|
         -> f32 {
            let mut phase = 0.0f32;
            let mut rms = 0.0f32;
            for iteration in 0..4 {
                let input: Vec<f32> = (0..block)
                    .map(|_| {
                        phase += omega;
                        phase.sin()
                    })
                    .collect();
                let mut out_l = vec![0.0f32; block];
                let mut out_r = vec![0.0f32; block];
                let inputs_bus = [AudioInputBus {
                    channels: &[input.as_slice(), input.as_slice()],
                }];
                let mut output_channels: [&mut [f32]; 2] =
                    [out_l.as_mut_slice(), out_r.as_mut_slice()];
                let mut outputs_bus = [AudioOutputBus {
                    channels: &mut output_channels,
                }];
                let midi_in: &[Vec<MidiEvent>] = &[];
                let midi_out: &mut [Vec<MidiEvent>] = &mut [];
                let mut context = ModuleProcessContext {
                    transport: TransportState::default(),
                    sample_rate: 48_000.0,
                    num_samples: block,
                    parameters: params,
                    inputs: &inputs_bus,
                    outputs: &mut outputs_bus,
                    midi_in,
                    midi_out,
                };
                assert!(filter.process(&mut context));
                if iteration == 3 {
                    rms = (out_l.iter().map(|value| value * value).sum::<f32>()
                        / block as f32)
                        .sqrt();
                }
            }
            rms
        };
        params[0] = FILTER_TYPE_BPN as f32 / (FILTER_TYPE_COUNT - 1) as f32;
        params[1] = FILTER_PARAMS[1].plain_to_normalized(220.0);
        params[5] = 0.0; // band-pass
        filter.configure(48_000.0, 2048).expect("configure");
        let bandpass = measure_cutoff(&mut filter, &params);
        params[5] = 1.0; // notch
        filter.configure(48_000.0, 2048).expect("configure");
        let notch = measure_cutoff(&mut filter, &params);
        assert!(
            notch < bandpass * 0.5,
            "BPN notch should attenuate the cutoff tone: bandpass {bandpass}, notch {notch}"
        );
    }

    #[test]
    fn step_sequencer_syncs_direction_and_step_values_to_host_transport() {
        let (control, mut sequencer) = control_and_module(ModuleKind::StepSequencer);
        let mut params = ModuleState::default_for(ModuleKind::StepSequencer).params;
        params[1] = STEP_SEQUENCER_PARAMS[1].plain_to_normalized(4.0); // 4 steps
        for (index, value) in [0.1f32, 0.2, 0.3, 0.4].into_iter().enumerate() {
            assert!(control.set_sequencer_step(index, value));
        }
        // 1/16 at 120 BPM = 0.25 beat = 6000 samples.
        let mut run = |params: &[f32], beats: &[f64]| -> Vec<f32> {
            sequencer.configure(48_000.0, 2048).expect("configure");
            let mut values = Vec::new();
            for &pos_beats in beats {
                let transport = TransportState {
                    playing: true,
                    tempo: 120.0,
                    pos_beats,
                    ..TransportState::default()
                };
                let mut outputs: [AudioOutputBus<'_>; 0] = [];
                let midi_in: &[Vec<MidiEvent>] = &[];
                let midi_out: &mut [Vec<MidiEvent>] = &mut [];
                let mut context = ModuleProcessContext {
                    transport,
                    sample_rate: 48_000.0,
                    num_samples: 1,
                    parameters: params,
                    inputs: &[],
                    outputs: &mut outputs,
                    midi_in,
                    midi_out,
                };
                assert!(sequencer.process(&mut context));
                values.push(control.modulation());
            }
            values
        };
        let beats: Vec<f64> = (0..8).map(|step| step as f64 * 0.25).collect();
        let forward = run(&params, &beats);
        assert_eq!(forward, vec![0.1, 0.2, 0.3, 0.4, 0.1, 0.2, 0.3, 0.4]);
        // Direction = Reverse.
        params[2] = 1.0 / 3.0;
        let reverse = run(&params, &beats);
        assert_eq!(reverse, vec![0.4, 0.3, 0.2, 0.1, 0.4, 0.3, 0.2, 0.1]);
        // Direction = Ping-Pong (endpoints are not repeated between cycles).
        params[2] = 2.0 / 3.0;
        let ping_pong = run(&params, &beats);
        assert_eq!(
            ping_pong,
            vec![0.1, 0.2, 0.3, 0.4, 0.3, 0.2, 0.1, 0.2]
        );
        // Direction = Random: deterministic and every value comes from the programmed steps.
        params[2] = 1.0;
        let random_a = run(&params, &beats);
        let random_b = run(&params, &beats);
        assert_eq!(random_a, random_b);
        for value in random_a {
            assert!([0.1f32, 0.2, 0.3, 0.4].contains(&value));
        }
    }

    #[test]
    fn step_sequencer_smoothing_amount_and_free_running_clock() {
        let (control, mut sequencer) = control_and_module(ModuleKind::StepSequencer);
        let mut params = ModuleState::default_for(ModuleKind::StepSequencer).params;
        params[1] = STEP_SEQUENCER_PARAMS[1].plain_to_normalized(2.0); // 2 steps
        assert!(control.set_sequencer_step(0, 0.0));
        assert!(control.set_sequencer_step(1, 1.0));
        let sample_at = |sequencer: &mut Box<dyn BuiltinModule>, params: &[f32], pos_beats: f64| {
            let transport = TransportState {
                playing: true,
                tempo: 120.0,
                pos_beats,
                ..TransportState::default()
            };
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let midi_in: &[Vec<MidiEvent>] = &[];
            let midi_out: &mut [Vec<MidiEvent>] = &mut [];
            let mut context = ModuleProcessContext {
                transport,
                sample_rate: 48_000.0,
                num_samples: 1,
                parameters: params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out,
            };
            assert!(sequencer.process(&mut context));
            control.modulation()
        };
        // Smooth 50 %: step 1 ramps from 0 to 1 over the first half of the step.
        params[3] = 0.5;
        sequencer.configure(48_000.0, 2048).expect("configure");
        let step = 0.25; // 1/16 at 2 beats/s
        assert!((sample_at(&mut sequencer, &params, step) - 0.0).abs() < 1e-6);
        assert!((sample_at(&mut sequencer, &params, step * 1.25) - 0.5).abs() < 1e-5);
        assert!((sample_at(&mut sequencer, &params, step * 1.5) - 1.0).abs() < 1e-5);
        assert!((sample_at(&mut sequencer, &params, step * 1.9) - 1.0).abs() < 1e-5);
        // Amount scales the modulation output.
        params[3] = 0.0;
        params[4] = 0.5;
        assert!((sample_at(&mut sequencer, &params, step) - 0.5).abs() < 1e-5);
        // Free-running when the transport is stopped: advances by block length.
        params[4] = 1.0;
        sequencer.configure(48_000.0, 2048).expect("configure");
        let stopped = TransportState::default();
        let mut values = Vec::new();
        for _ in 0..4 {
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let midi_in: &[Vec<MidiEvent>] = &[];
            let midi_out: &mut [Vec<MidiEvent>] = &mut [];
            let mut context = ModuleProcessContext {
                transport: stopped,
                sample_rate: 48_000.0,
                num_samples: 6000, // one 1/16 step at 120 BPM
                parameters: &params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out,
            };
            assert!(sequencer.process(&mut context));
            values.push(control.modulation());
        }
        assert_eq!(values, vec![0.0, 1.0, 0.0, 1.0]);
    }

    #[test]
    fn step_sequencer_free_rate_uses_frequency_in_hz_independently_of_transport() {
        let (control, mut sequencer) = control_and_module(ModuleKind::StepSequencer);
        let mut params = ModuleState::default_for(ModuleKind::StepSequencer).params;
        params[1] = STEP_SEQUENCER_PARAMS[1].plain_to_normalized(2.0); // 2 steps
        params[5] = 0.0; // id 6: tempo sync off
        params[6] = STEP_SEQUENCER_PARAMS[6].plain_to_normalized(2.0); // id 7: 2 Hz -> 0.5 s/step
        assert!(control.set_sequencer_step(0, 0.0));
        assert!(control.set_sequencer_step(1, 1.0));
        sequencer.configure(48_000.0, 2048).expect("configure");
        let mut values = Vec::new();
        for block in 0..4usize {
            let transport = TransportState {
                playing: true,
                tempo: 120.0,
                // Jumping transport positions must not affect the free-running clock.
                pos_beats: block as f64 * 10.0,
                ..TransportState::default()
            };
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let midi_in: &[Vec<MidiEvent>] = &[];
            let midi_out: &mut [Vec<MidiEvent>] = &mut [];
            let mut context = ModuleProcessContext {
                transport,
                sample_rate: 48_000.0,
                // One step at 2 Hz (48000 / 2 = 24000), plus one sample of margin so the
                // logarithmic frequency normalization rounding never lands just below a step.
                num_samples: 24_001,
                parameters: &params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out,
            };
            assert!(sequencer.process(&mut context));
            values.push(control.modulation());
        }
        assert_eq!(values, vec![0.0, 1.0, 0.0, 1.0]);
    }

    #[test]
    fn utility_matches_ableton_controls_phase_mode_width_mono_bass_and_dc() {
        let (control, mut utility) = control_and_module(ModuleKind::Utility);
        let mut params = ModuleState::default_for(ModuleKind::Utility).params;
        let run = |utility: &mut Box<dyn BuiltinModule>,
                   params: &[f32],
                   in_l: &[f32],
                   in_r: &[f32]| -> (Vec<f32>, Vec<f32>) {
            let block = in_l.len();
            let mut out_l = vec![0.0f32; block];
            let mut out_r = vec![0.0f32; block];
            let inputs_bus = [AudioInputBus {
                channels: &[in_l, in_r],
            }];
            let mut output_channels: [&mut [f32]; 2] =
                [out_l.as_mut_slice(), out_r.as_mut_slice()];
            let mut outputs_bus = [AudioOutputBus {
                channels: &mut output_channels,
            }];
            let midi_in: &[Vec<MidiEvent>] = &[];
            let midi_out: &mut [Vec<MidiEvent>] = &mut [];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: block,
                parameters: params,
                inputs: &inputs_bus,
                outputs: &mut outputs_bus,
                midi_in,
                midi_out,
            };
            assert!(utility.process(&mut context));
            (out_l, out_r)
        };
        let left = [1.0f32; 64];
        let right = [-0.5f32; 64];
        // Default: unity gain, centre balance, width 100 %, stereo.
        let (l, r) = run(&mut utility, &params, &left, &right);
        assert!((l[63] - 1.0).abs() < 1e-5 && (r[63] + 0.5).abs() < 1e-5);
        assert_eq!(UTILITY_PARAMS[1].display(params[1]), "C");
        // Separate left/right phase inversion.
        params[2] = 1.0; // phase L (id 3)
        let (l, r) = run(&mut utility, &params, &left, &right);
        assert!((l[63] + 1.0).abs() < 1e-5 && (r[63] + 0.5).abs() < 1e-5);
        params[5] = 1.0; // phase R (id 6)
        let (l, r) = run(&mut utility, &params, &left, &right);
        assert!((l[63] + 1.0).abs() < 1e-5 && (r[63] - 0.5).abs() < 1e-5);
        params[2] = 0.0;
        params[5] = 0.0;
        // Channel modes: Left, Right and Swap.
        for (mode, expected_l, expected_r) in [
            (1.0f32 / 3.0, 1.0f32, 1.0f32),
            (2.0 / 3.0, -0.5, -0.5),
            (1.0, -0.5, 1.0),
        ] {
            params[6] = mode;
            let (l, r) = run(&mut utility, &params, &left, &right);
            assert!((l[63] - expected_l).abs() < 1e-5, "mode {mode} L {}", l[63]);
            assert!((r[63] - expected_r).abs() < 1e-5, "mode {mode} R {}", r[63]);
        }
        params[6] = 0.0; // back to Stereo
        // Width 0 % collapses to mono, 200 % doubles the side signal while keeping the mid level.
        params[7] = 0.0;
        let (l, r) = run(&mut utility, &params, &left, &right);
        assert!((l[63] - 0.25).abs() < 1e-5 && (r[63] - 0.25).abs() < 1e-5);
        params[7] = 1.0;
        let (l, r) = run(&mut utility, &params, &left, &right);
        assert!((l[63] - 1.75).abs() < 1e-5 && (r[63] + 1.25).abs() < 1e-5);
        params[7] = 0.75; // 150 %: widened stereo, mid level preserved
        let (l, r) = run(&mut utility, &params, &left, &right);
        let mid = 0.25f32;
        let side = 0.75f32;
        assert!((l[63] - (mid + side * 1.5)).abs() < 1e-5, "width 150% L {}", l[63]);
        assert!((r[63] - (mid - side * 1.5)).abs() < 1e-5, "width 150% R {}", r[63]);
        params[7] = 0.5; // 100 %
        // Mono button sums both channels.
        params[3] = 1.0;
        let (l, r) = run(&mut utility, &params, &left, &right);
        assert!((l[63] - 0.25).abs() < 1e-5 && (r[63] - 0.25).abs() < 1e-5);
        params[3] = 0.0;
        // Balance right attenuates the left channel only, and gain applies +3 dB.
        params[1] = 0.875; // +75 % -> 0.25 left balance, 1.0 right balance
        params[0] = UTILITY_PARAMS[0].plain_to_normalized(3.0);
        let db_gain = 10.0f32.powf(3.0 / 20.0);
        let (l, r) = run(&mut utility, &params, &left, &right);
        assert!((l[63] - 0.25 * db_gain).abs() < 1e-4);
        assert!((r[63] + 0.5 * db_gain).abs() < 1e-4);
        assert_eq!(UTILITY_PARAMS[1].display(params[1]), "R 75");
        params[1] = 0.5;
        params[0] = UTILITY_PARAMS[0].default_normalized;
        // Bass Mono: a DC/low-frequency difference collapses to the same mono value on both sides.
        params[8] = 1.0; // id 9: Bass Mono
        utility.configure(48_000.0, 2048).expect("configure");
        let block = 9600usize;
        let low_l = vec![1.0f32; block];
        let low_r = vec![0.0f32; block];
        let (l, r) = run(&mut utility, &params, &low_l, &low_r);
        assert!((l[block - 1] - 0.5).abs() < 0.02, "bass mono L {}", l[block - 1]);
        assert!((r[block - 1] - 0.5).abs() < 0.02, "bass mono R {}", r[block - 1]);
        params[8] = 0.0;
        params[10] = 1.0; // bass mono audition
        utility.configure(48_000.0, 2048).expect("configure");
        let (l, r) = run(&mut utility, &params, &low_l, &low_r);
        assert!((l[block - 1] - 0.5).abs() < 0.02, "audition L {}", l[block - 1]);
        assert!((r[block - 1] - 0.5).abs() < 0.02, "audition R {}", r[block - 1]);
        params[10] = 0.0;
        // DC filter removes a constant offset over time.
        params[11] = 1.0;
        utility.configure(48_000.0, 2048).expect("configure");
        let (l, r) = run(&mut utility, &params, &low_l, &low_r);
        assert!(l[block - 1].abs() < 1e-2, "DC L {}", l[block - 1]);
        assert!(r[block - 1].abs() < 1e-2, "DC R {}", r[block - 1]);
        params[11] = 0.0;
        // Mute.
        params[4] = 1.0;
        utility.configure(48_000.0, 2048).expect("configure");
        let (l, r) = run(&mut utility, &params, &left, &right);
        assert!(l[63].abs() < 1e-5, "muted left: {}", l[63]);
        assert!(r[63].abs() < 1e-5, "muted right: {}", r[63]);
        let _ = control;
    }

    #[test]
    fn midi_channel_selector_filters_and_remaps_channels() {
        let (control, mut selector) = control_and_module(ModuleKind::MidiChannelSelector);
        let mut params = ModuleState::default_for(ModuleKind::MidiChannelSelector).params;
        params[0] = 0.0; // filter mode
        // Keep only channels 1 and 3 (internal 0 and 2).
        control.set_channel_mask((1 << 0) | (1 << 2));
        let input = vec![
            MidiEvent::NoteOn { offset: 0, channel: 0, key: 60, velocity: 0.8, note_id: None },
            MidiEvent::NoteOn { offset: 1, channel: 1, key: 61, velocity: 0.8, note_id: None },
            MidiEvent::ControlChange { offset: 2, channel: 2, controller: 7, value: 100 },
        ];
        let midi_in = [input];
        let mut midi_out = [Vec::with_capacity(512)];
        assert!(process_midi_no_audio(
            selector.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert_eq!(midi_out[0].len(), 2);
        assert_eq!(midi_out[0][0].channel(), 0);
        assert_eq!(midi_out[0][1].channel(), 2);
        assert_eq!(control.midi_input_channel(), Some(2));

        // Remap mode: channel 1 (internal 0) -> channel 5 (internal 4), others unchanged.
        midi_out[0].clear();
        params[0] = 1.0;
        params[1] = 0.0;
        params[2] = 4.0 / 15.0;
        assert!(process_midi_no_audio(
            selector.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert_eq!(midi_out[0].len(), 3);
        assert_eq!(midi_out[0][0].channel(), 4);
        assert_eq!(midi_out[0][1].channel(), 1);
        assert_eq!(midi_out[0][2].channel(), 2);
    }

    #[test]
    fn midi_splitter_routes_notes_and_follows_note_off_after_rule_change() {
        let (control, mut splitter) = control_and_module(ModuleKind::MidiSplitter);
        let mut params = ModuleState::default_for(ModuleKind::MidiSplitter).params;
        // Default rules: output 0 = keys 0..=59, output 1 = keys 60..=127, outputs 2/3 off.
        let note_on_low = vec![MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 48,
            velocity: 0.8,
            note_id: None,
        }];
        let midi_in = [note_on_low];
        let mut midi_out: Vec<Vec<MidiEvent>> = (0..MODULE_SPLITTER_OUTPUT_COUNT)
            .map(|_| Vec::with_capacity(512))
            .collect();
        assert!(process_midi_no_audio(
            splitter.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert_eq!(midi_out[0].len(), 1);
        assert!(midi_out[1].is_empty());
        assert_eq!(control.splitter_input_monitor(), Some((48, 102)));

        // High note goes to output 1.
        let note_on_high = vec![MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key: 72,
            velocity: 0.8,
            note_id: None,
        }];
        let midi_in = [note_on_high];
        for buffer in &mut midi_out {
            buffer.clear();
        }
        assert!(process_midi_no_audio(
            splitter.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert!(midi_out[0].is_empty());
        assert_eq!(midi_out[1].len(), 1);

        // Change the rules while the low note (48) is still held: output 0 now only accepts
        // keys 60..=127, output 1 accepts 0..=127. The note-off must still follow the note-on
        // route (output 0).
        let mut rule0 = control.splitter_rule(0);
        rule0.key_min = 60;
        rule0.key_max = 127;
        control.set_splitter_rule(0, rule0);
        let note_off = vec![MidiEvent::NoteOff {
            offset: 0,
            channel: 0,
            key: 48,
            velocity: 0.0,
            note_id: None,
        }];
        let midi_in = [note_off];
        for buffer in &mut midi_out {
            buffer.clear();
        }
        assert!(process_midi_no_audio(
            splitter.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert_eq!(midi_out[0].len(), 1, "note-off follows original route");
        assert!(midi_out[1].is_empty());

        // Rest output receives events matching no rule.
        let mut rule0 = control.splitter_rule(0);
        rule0.enabled = false;
        control.set_splitter_rule(0, rule0);
        let mut rule1 = control.splitter_rule(1);
        rule1.enabled = false;
        control.set_splitter_rule(1, rule1);
        control.set_splitter_rest_enabled(true);
        params[0] = 1.0;
        let cc = vec![MidiEvent::ControlChange {
            offset: 0,
            channel: 4,
            controller: 7,
            value: 90,
        }];
        let midi_in = [cc];
        for buffer in &mut midi_out {
            buffer.clear();
        }
        assert!(process_midi_no_audio(
            splitter.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert!(midi_out[0].is_empty() && midi_out[1].is_empty());
        assert_eq!(midi_out[MODULE_SPLITTER_RULE_COUNT].len(), 1);
    }

    #[test]
    fn midi_splitter_routes_velocity_zero_note_on_and_many_held_notes() {
        let (control, mut splitter) = control_and_module(ModuleKind::MidiSplitter);
        let params = ModuleState::default_for(ModuleKind::MidiSplitter).params;
        let mut midi_out: Vec<Vec<MidiEvent>> = (0..MODULE_SPLITTER_OUTPUT_COUNT)
            .map(|_| Vec::with_capacity(512))
            .collect();
        // Hold more notes than the old 256-slot table could track, across all channels.
        for channel in 0..16u8 {
            for key in 0..48u8 {
                let note_on = vec![MidiEvent::NoteOn {
                    offset: 0,
                    channel,
                    key,
                    velocity: 0.8,
                    note_id: None,
                }];
                let midi_in = [note_on];
                for buffer in &mut midi_out {
                    buffer.clear();
                }
                assert!(process_midi_no_audio(
                    splitter.as_mut(),
                    &params,
                    &midi_in,
                    &mut midi_out,
                    16
                ));
                assert_eq!(midi_out[0].len(), 1);
            }
        }
        // A velocity-zero note-on is a note-off and must follow the recorded route.
        let release = vec![MidiEvent::NoteOn {
            offset: 0,
            channel: 7,
            key: 40,
            velocity: 0.0,
            note_id: None,
        }];
        let midi_in = [release];
        for buffer in &mut midi_out {
            buffer.clear();
        }
        assert!(process_midi_no_audio(
            splitter.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert_eq!(midi_out[0].len(), 1);
        assert!(midi_out[0][0].is_note_on_or_off());
        let _ = &control;
    }

    #[test]
    fn transpose_and_velocity_curve_transform_notes_and_key_range_filters() {
        let (_, mut module) = control_and_module(ModuleKind::MidiTransposeVelocity);
        let mut params = ModuleState::default_for(ModuleKind::MidiTransposeVelocity).params;
        params[0] = MIDI_TRANSPOSE_VELOCITY_PARAMS[0].plain_to_normalized(12.0);
        params[1] = MIDI_TRANSPOSE_VELOCITY_PARAMS[1].plain_to_normalized(1.0); // +12 => +24
        params[2] = 0.0;
        params[3] = 1.0;
        params[4] = 0.5; // linear velocity curve
        let input = vec![
            MidiEvent::NoteOn { offset: 0, channel: 0, key: 60, velocity: 0.5, note_id: None },
            MidiEvent::NoteOff { offset: 1, channel: 0, key: 60, velocity: 0.0, note_id: None },
        ];
        let midi_in = [input];
        let mut midi_out = [Vec::with_capacity(512)];
        assert!(process_midi_no_audio(
            module.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert_eq!(midi_out[0].len(), 2);
        assert_eq!(midi_out[0][0].key(), Some(84));
        assert_eq!(midi_out[0][1].key(), Some(84));
        match midi_out[0][0] {
            MidiEvent::NoteOn { velocity, .. } => assert!((velocity - 0.5).abs() < 1e-3),
            _ => panic!("expected note on"),
        }
        // Key range limits drop notes outside 70..=80 (input key 60 is outside).
        params[2] = MIDI_TRANSPOSE_VELOCITY_PARAMS[2].plain_to_normalized(70.0);
        params[3] = MIDI_TRANSPOSE_VELOCITY_PARAMS[3].plain_to_normalized(80.0);
        midi_out[0].clear();
        assert!(process_midi_no_audio(
            module.as_mut(),
            &params,
            &midi_in,
            &mut midi_out,
            16
        ));
        assert!(midi_out[0].is_empty());
    }

    #[test]
    fn module_state_roundtrips_through_control_and_sanitizes_values() {
        let mut state = ModuleState::default_for(ModuleKind::Lfo);
        state.params[0] = 2.0; // clamps
        state.set_parameter(4, 5.0 / 7.0);
        let sanitized = state.clone().sanitized();
        assert_eq!(sanitized.params[0], 1.0);
        assert!((sanitized.parameter(4) - 5.0 / 7.0).abs() < 1e-6);
        let control = ModuleControl::new(&ModuleState::default_for(ModuleKind::Lfo));
        assert!(control.set_state(&sanitized));
        assert!(!control.set_state(&ModuleState::default_for(ModuleKind::Envelope)));
        let restored = control.state();
        assert_eq!(restored.kind, ModuleKind::Lfo);
        assert_eq!(restored.params, sanitized.params);
        // Specialized state fields round-trip too.
        let mut selector = ModuleState::default_for(ModuleKind::MidiChannelSelector);
        selector.channel_mask = 0b1010_0101;
        let control = ModuleControl::new(&selector);
        assert_eq!(control.channel_mask(), 0b1010_0101);
        assert_eq!(control.state().channel_mask, 0b1010_0101);
        let mut splitter = ModuleState::default_for(ModuleKind::MidiSplitter);
        splitter.splitter_rules[2] = SplitterRule {
            enabled: true,
            key_min: 40,
            key_max: 30, // swapped by sanitize
            velocity_min: 100,
            velocity_max: 20,
            channel_mask: 0b11,
            notes: true,
            cc: false,
            pitch_bend: true,
        };
        splitter.splitter_names[2] = "  Melody with a very long custom name  ".to_string();
        let control = ModuleControl::new(&splitter);
        let rule = control.splitter_rule(2);
        assert_eq!((rule.key_min, rule.key_max), (30, 40));
        assert_eq!((rule.velocity_min, rule.velocity_max), (20, 100));
        let names = control.state().splitter_names;
        assert_eq!(names[0], "Output");
        assert_eq!(names[1], "Output");
        assert_eq!(names[2].chars().count(), 24);
        assert!(names[2].starts_with("Melody"));
    }

    #[test]
    fn audio_sidechain_tracks_audio_level_with_attack_release_gain_and_rms() {
        let (control, mut sidechain) = control_and_module(ModuleKind::AudioSidechain);
        let ports = ModuleKind::AudioSidechain.ports();
        assert_eq!(ports.audio_inputs, &[2]);
        assert!(ports.audio_outputs.is_empty());
        assert!(ModuleKind::AudioSidechain.is_modulator());
        let mut params = ModuleState::default_for(ModuleKind::AudioSidechain).params;
        // Peak detection, 0 dB gain, default fast attack (~5 ms) and ~158 ms release.
        params[3] = 0.0;
        let run = |module: &mut Box<dyn BuiltinModule>,
                   params: &[f32],
                   left: &[f32],
                   right: &[f32]| {
            let mut out_l = vec![0.0f32; left.len()];
            let mut out_r = vec![0.0f32; right.len()];
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let inputs = [AudioInputBus {
                channels: &[left, right],
            }];
            let midi_in: &[Vec<MidiEvent>] = &[];
            let midi_out: &mut [Vec<MidiEvent>] = &mut [];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: left.len(),
                parameters: params,
                inputs: &inputs,
                outputs: &mut outputs,
                midi_in,
                midi_out,
            };
            let _ = (&mut out_l, &mut out_r);
            assert!(module.process(&mut context));
        };

        // A 0.5 peak on the right channel alone rises quickly to ~0.5.
        let active: Vec<f32> = vec![0.5; 4800];
        let silence: Vec<f32> = vec![0.0; 48_000];
        let zeros: Vec<f32> = vec![0.0; 4800];
        run(&mut sidechain, &params, &zeros, &active);
        let level = control.modulation();
        assert!(
            (level - 0.5).abs() < 0.02,
            "peak follower should reach 0.5, got {level}"
        );
        // Removing the input makes the envelope release toward zero.
        run(&mut sidechain, &params, &silence, &silence);
        let released = control.modulation();
        assert!(
            released < level * 0.1 && released >= 0.0,
            "release should decay the envelope: {released} from {level}"
        );
        // Input gain amplifies the tracked level (and saturates at 1.0).
        params[2] = AUDIO_SIDECHAIN_PARAMS[2].plain_to_normalized(12.0);
        let half: Vec<f32> = vec![0.25; 4800];
        run(&mut sidechain, &params, &half, &half);
        let boosted = control.modulation();
        assert!(
            boosted > 0.95,
            "0.25 input with +12 dB gain should approach saturation, got {boosted}"
        );
        // RMS mode measures the energy of a sine (0.5 amplitude => ~0.354 RMS).
        params[2] = AUDIO_SIDECHAIN_PARAMS[2].plain_to_normalized(0.0);
        params[3] = 1.0;
        run(&mut sidechain, &params, &silence, &silence);
        let mut phase = 0.0f32;
        let sine: Vec<f32> = (0..4800)
            .map(|_| {
                phase += std::f32::consts::TAU * 100.0 / 48_000.0;
                0.5 * phase.sin()
            })
            .collect();
        run(&mut sidechain, &params, &sine, &sine);
        let rms_level = control.modulation();
        assert!(
            (rms_level - 0.3536).abs() < 0.03,
            "RMS follower should track ~0.354 for a 0.5 sine, got {rms_level}"
        );
        // Stopping/resetting clears the modulation output.
        sidechain.all_notes_off();
        assert_eq!(control.modulation(), 0.0);
    }

    fn arp_plain(id: ParamId, plain: f64) -> f32 {
        ARP_PARAMS[id as usize - 1].plain_to_normalized(plain)
    }

    fn arp_choice(_id: ParamId, index: usize, count: usize) -> f32 {
        index as f32 / (count - 1) as f32
    }

    fn arp_note_on(offset: u32, channel: u8, key: u8, velocity: f32) -> MidiEvent {
        MidiEvent::NoteOn {
            offset,
            channel,
            key,
            velocity,
            note_id: None,
        }
    }

    fn arp_note_off(offset: u32, channel: u8, key: u8) -> MidiEvent {
        MidiEvent::note_off(offset, channel, key)
    }

    fn run_arp_block(
        module: &mut dyn BuiltinModule,
        params: &[f32],
        transport: TransportState,
        num_samples: usize,
        midi_in: Vec<MidiEvent>,
    ) -> Vec<MidiEvent> {
        let input_buffers = [midi_in];
        let mut output_buffers = [Vec::with_capacity(MODULE_MIDI_CAPACITY)];
        let mut outputs: [AudioOutputBus<'_>; 0] = [];
        let mut context = ModuleProcessContext {
            transport,
            sample_rate: 48_000.0,
            num_samples,
            parameters: params,
            inputs: &[],
            outputs: &mut outputs,
            midi_in: &input_buffers,
            midi_out: &mut output_buffers,
        };
        assert!(module.process(&mut context));
        output_buffers[0].clone()
    }

    fn make_arp() -> (Arc<ModuleControl>, ArpModule) {
        let state = ModuleState::default_for(ModuleKind::Arp);
        let control = Arc::new(ModuleControl::new(&state));
        let mut arp = ArpModule::new(Arc::clone(&control));
        arp.configure(48_000.0, 2048).expect("configure arp");
        (control, arp)
    }

    fn arp_set_chord(arp: &mut ArpModule, notes: &[(u8, f32)]) {
        for (index, &(key, velocity)) in notes.iter().enumerate() {
            arp.chord[index] = ArpChordNote {
                key,
                channel: 0,
                velocity,
            };
        }
        arp.chord_len = notes.len();
        arp.chord_version = arp.chord_version.wrapping_add(1);
    }

    #[test]
    fn arpeggiator_syncs_up_notes_to_host_transport_with_gate() {
        let (_, mut arp) = control_and_module(ModuleKind::Arp);
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[10] = arp_plain(11, 0.5); // gate 50 %
        let block = 480usize;
        let mut transport = TransportState {
            playing: true,
            tempo: 120.0,
            pos_beats: 0.0,
            ..TransportState::default()
        };
        let mut onsets = Vec::new();
        let mut keys = Vec::new();
        let mut offsets = Vec::new();
        for block_index in 0..50usize {
            let input = if block_index == 0 {
                vec![
                    arp_note_on(0, 0, 60, 0.8),
                    arp_note_on(0, 0, 64, 0.7),
                    arp_note_on(0, 0, 67, 0.6),
                ]
            } else {
                Vec::new()
            };
            for event in run_arp_block(&mut *arp, &params, transport, block, input) {
                let absolute = block_index * block + event.offset() as usize;
                match event {
                    MidiEvent::NoteOn { key, .. } => {
                        onsets.push(absolute);
                        keys.push(key);
                    }
                    MidiEvent::NoteOff { .. } => offsets.push(absolute),
                    _ => {}
                }
            }
            transport.pos_beats =
                ((block_index + 1) * block) as f64 * 120.0 / (60.0 * 48_000.0);
        }
        assert_eq!(keys, vec![60, 64, 67, 60]);
        assert_eq!(onsets, vec![0, 6000, 12_000, 18_000]);
        assert_eq!(offsets, vec![3000, 9000, 15_000, 21_000]);
    }

    #[test]
    fn arpeggiator_note_and_octave_orders_match_the_expected_patterns() {
        let (_, mut arp) = make_arp();
        arp_set_chord(&mut arp, &[(64, 0.7), (67, 0.7), (60, 0.7)]); // played E, G, C
        let sequence = |arp: &mut ArpModule,
                        note_order: usize,
                        octave_order: usize,
                        octaves: usize|
         -> Vec<u8> {
            let mut params = ModuleState::default_for(ModuleKind::Arp).params;
            params[2] = arp_choice(3, note_order, 18);
            params[3] = arp_choice(4, octave_order, 8);
            params[6] = arp_plain(7, octaves as f64);
            arp.build_sequence(&ArpParams::from_parameters(&params));
            arp.sequence[..arp.sequence_len]
                .iter()
                .map(|note| note.key)
                .collect()
        };
        // 0 As Played (octave Up): played order inside each octave.
        assert_eq!(sequence(&mut arp, 0, 0, 2), vec![64, 67, 60, 76, 79, 72]);
        // 1 Up / 2 Down with Octave Order Up then Down.
        assert_eq!(sequence(&mut arp, 1, 0, 2), vec![60, 64, 67, 72, 76, 79]);
        assert_eq!(sequence(&mut arp, 1, 1, 2), vec![72, 76, 79, 60, 64, 67]);
        assert_eq!(sequence(&mut arp, 2, 0, 2), vec![67, 64, 60, 79, 76, 72]);
        // 3 Up->Down, 4 Up->Down 2 (global, ignores Octave Order).
        assert_eq!(
            sequence(&mut arp, 3, 0, 2),
            vec![60, 64, 67, 72, 76, 79, 76, 72, 67, 64]
        );
        assert_eq!(
            sequence(&mut arp, 4, 0, 2),
            vec![60, 64, 67, 72, 76, 79, 79, 76, 72, 67, 64, 60]
        );
        // 5 Up->Down Oct (within each octave).
        assert_eq!(
            sequence(&mut arp, 5, 0, 2),
            vec![60, 64, 67, 64, 72, 76, 79, 76]
        );
        // 6 Up-><-Down, 8 Down->Up, 10 Down->Up Oct, 11 Down-><-Up, 13 Xross.
        assert_eq!(sequence(&mut arp, 6, 0, 2), vec![60, 79, 64, 76, 67, 72]);
        assert_eq!(
            sequence(&mut arp, 8, 0, 2),
            vec![79, 76, 72, 67, 64, 60, 64, 67, 72, 76]
        );
        assert_eq!(
            sequence(&mut arp, 10, 0, 2),
            vec![67, 64, 60, 64, 79, 76, 72, 76]
        );
        assert_eq!(sequence(&mut arp, 11, 0, 2), vec![79, 60, 76, 64, 72, 67]);
        assert_eq!(sequence(&mut arp, 13, 0, 2), vec![60, 79, 76, 64, 67, 72]);
        // Octave order Up->Down (endpoints not repeated) and Up->Down 2 (endpoints repeated)
        // affect Up traversal: 3 octaves => 3 + 1 = 4 octave blocks, 2 octaves 2 => 4 blocks.
        let up_down_octaves = sequence(&mut arp, 1, 2, 3);
        assert_eq!(up_down_octaves.len(), 12);
        assert_eq!(&up_down_octaves[..3], &[60, 64, 67]);
        assert_eq!(&up_down_octaves[3..6], &[72, 76, 79]);
        assert_eq!(&up_down_octaves[6..9], &[84, 88, 91]);
        assert_eq!(&up_down_octaves[9..12], &[72, 76, 79]);
        assert_eq!(sequence(&mut arp, 1, 3, 2).len(), 12);
        // 15 Random Once repeats the same permutation on the next build only if we reuse it; a
        // direct build is deterministic for the same RNG seed and contains every note once.
        let random_once = sequence(&mut arp, 15, 0, 2);
        assert_eq!(random_once.len(), 6);
        let mut sorted = random_once.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![60, 64, 67, 72, 76, 79]);
        // 17 Random Oct permutes notes inside each octave.
        let random_oct = sequence(&mut arp, 17, 0, 2);
        assert_eq!(random_oct.len(), 6);
        let mut low: Vec<u8> = random_oct.iter().copied().filter(|key| *key < 72).collect();
        low.sort_unstable();
        assert_eq!(low, vec![60, 64, 67]);
    }

    #[test]
    fn arpeggiator_swing_shift_rest_and_probability_shape_free_running_timing() {
        let (_, mut arp) = control_and_module(ModuleKind::Arp);
        let transport = TransportState::default(); // stopped: free-running clock
        let block = 480usize;
        let collect_onsets = |arp: &mut Box<dyn BuiltinModule>, params: &[f32], blocks: usize| {
            let mut onsets = Vec::new();
            let mut keys = Vec::new();
            for block_index in 0..blocks {
                let input = if block_index == 0 {
                    vec![arp_note_on(0, 0, 60, 0.8)]
                } else {
                    Vec::new()
                };
                for event in run_arp_block(&mut **arp, params, transport, block, input) {
                    if let MidiEvent::NoteOn { key, .. } = event {
                        onsets.push(block_index * block + event.offset() as usize);
                        keys.push(key);
                    }
                }
            }
            (onsets, keys)
        };

        // Swing 100 % with gate 100 %: odd steps start half a step late and are shortened.
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[14] = arp_plain(15, 1.0);
        let (onsets, _) = collect_onsets(&mut arp, &params, 50);
        assert_eq!(onsets, vec![0, 9000, 12_000, 21_000]);

        // Shift +50 % with gate 25 %: every note moves half a step later.
        arp.configure(48_000.0, 2048).expect("reconfigure");
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[10] = arp_plain(11, 0.25);
        params[12] = arp_plain(13, 0.5);
        let (onsets, _) = collect_onsets(&mut arp, &params, 50);
        assert_eq!(onsets, vec![3000, 9000, 15_000, 21_000]);

        // Rest 2: after each single-note cycle two silent steps elapse (18 000 samples period).
        arp.configure(48_000.0, 2048).expect("reconfigure");
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[19] = arp_plain(20, 2.0);
        let (onsets, _) = collect_onsets(&mut arp, &params, 100);
        assert_eq!(onsets[..3], [0, 18_000, 36_000]);

        // Note probability 0 %: the clock runs but no note is generated.
        arp.configure(48_000.0, 2048).expect("reconfigure");
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[16] = 0.0;
        let (onsets, _) = collect_onsets(&mut arp, &params, 50);
        assert!(onsets.is_empty());
    }

    #[test]
    fn arpeggiator_latch_new_chord_gesture_and_latch_off_release() {
        let (_, mut arp) = control_and_module(ModuleKind::Arp);
        let transport = TransportState::default();
        let block = 480usize;
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[10] = arp_plain(11, 0.5); // gate 50 % so notes end before the next block group
        params[21] = 1.0; // latch
        let mut notes = Vec::new(); // (absolute sample, key)
        let mut off_count_after_stop = 0usize;
        for block_index in 0..40usize {
            let input = match block_index {
                0 => vec![arp_note_on(0, 0, 60, 0.8), arp_note_on(0, 0, 64, 0.8)],
                1 => vec![arp_note_off(0, 0, 60), arp_note_off(0, 0, 64)],
                22 => vec![arp_note_on(0, 0, 67, 0.8)],
                23 => vec![arp_note_off(0, 0, 67)],
                27 => {
                    // Turning Latch off while no key is physically held must stop and release.
                    params[21] = 0.0;
                    Vec::new()
                }
                _ => Vec::new(),
            };
            for event in run_arp_block(&mut *arp, &params, transport, block, input) {
                match event {
                    MidiEvent::NoteOn { key, .. } => {
                        notes.push((block_index * block + event.offset() as usize, key));
                    }
                    MidiEvent::NoteOff { .. } if block_index == 27 => {
                        off_count_after_stop += 1;
                    }
                    _ => {}
                }
            }
        }
        // While latched, C/E keep arpeggiating after the physical note-offs.
        assert!(
            notes.iter().any(|&(sample, key)| sample == 6000 && key == 64),
            "notes: {notes:?}"
        );
        // The new single-note gesture at block 22 replaces the chord with G.
        let after_new = notes
            .iter()
            .filter(|&&(sample, _)| sample >= 22 * block)
            .cloned()
            .collect::<Vec<_>>();
        assert!(!after_new.is_empty());
        assert!(after_new.iter().all(|&(_, key)| key == 67));
        assert!(after_new.iter().any(|&(sample, _)| sample == 12_000));
        // Turning Latch off stops the sequence and releases the sounding note.
        assert!(!notes.iter().any(|&(sample, _)| sample >= 27 * block));
        assert!(off_count_after_stop >= 1);
    }

    #[test]
    fn arpeggiator_restart_velocity_probability_passthrough_and_all_notes_off() {
        let (_, mut arp) = control_and_module(ModuleKind::Arp);
        let transport = TransportState::default();
        let block = 500usize;

        // Restart on chord change: at sample 7000 the sequence jumps back to the first note.
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[10] = arp_plain(11, 0.5);
        params[20] = 1.0; // restart
        let mut notes = Vec::new();
        for block_index in 0..30usize {
            let input = match block_index {
                0 => vec![arp_note_on(0, 0, 60, 0.8), arp_note_on(0, 0, 64, 0.7)],
                14 => vec![arp_note_on(0, 0, 67, 0.6)], // absolute sample 7000
                _ => Vec::new(),
            };
            for event in run_arp_block(&mut *arp, &params, transport, block, input) {
                if let MidiEvent::NoteOn { key, .. } = event {
                    notes.push((block_index * block + event.offset() as usize, key));
                }
            }
        }
        assert!(notes.contains(&(0, 60)));
        assert!(notes.contains(&(6000, 64)));
        // The chord change restarts at the event sample with the sorted lowest note (C).
        assert!(notes.contains(&(7000, 60)));

        // Velocity mode Average +50 % scale: (0.4+0.8)/2=0.6 -> 0.6 + 0.4*0.5 = 0.8.
        arp.configure(48_000.0, 2048).expect("reconfigure");
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[4] = arp_choice(5, 5, 7); // Average
        params[8] = arp_plain(9, 0.5);
        let events = run_arp_block(
            &mut *arp,
            &params,
            transport,
            block,
            vec![arp_note_on(0, 0, 60, 0.4), arp_note_on(0, 0, 64, 0.8)],
        );
        let first_velocity = events
            .iter()
            .find_map(|event| match event {
                MidiEvent::NoteOn { velocity, .. } => Some(*velocity),
                _ => None,
            })
            .expect("first arpeggiated note");
        assert!((first_velocity - 0.8).abs() < 1.0e-4, "got {first_velocity}");

        // Non-note events pass through at their offsets.
        arp.configure(48_000.0, 2048).expect("reconfigure");
        let mut params = ModuleState::default_for(ModuleKind::Arp).params;
        params[16] = 0.0; // no notes, only passthrough
        let events = run_arp_block(
            &mut *arp,
            &params,
            transport,
            block,
            vec![
                MidiEvent::ControlChange {
                    offset: 5,
                    channel: 3,
                    controller: 74,
                    value: 100,
                },
                MidiEvent::PitchBend {
                    offset: 10,
                    channel: 3,
                    value: 9000,
                },
            ],
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].offset(), 5);
        assert_eq!(events[1].offset(), 10);

        // all_notes_off clears held notes and stops output until a new chord is played.
        arp.configure(48_000.0, 2048).expect("reconfigure");
        let params = ModuleState::default_for(ModuleKind::Arp).params;
        let _ = run_arp_block(
            &mut *arp,
            &params,
            transport,
            block,
            vec![arp_note_on(0, 0, 60, 0.8)],
        );
        arp.all_notes_off();
        let silent = run_arp_block(&mut *arp, &params, transport, block, Vec::new());
        assert!(silent.is_empty());
        // A fresh chord starts the sequence again from its first step.
        let restarted = run_arp_block(
            &mut *arp,
            &params,
            transport,
            block,
            vec![arp_note_on(0, 0, 62, 0.8)],
        );
        assert!(restarted
            .iter()
            .any(|event| matches!(event, MidiEvent::NoteOn { key: 62, .. })));
    }

    #[test]
    fn arpeggiator_handles_variable_block_sizes_and_loops() {
        let (_, mut arp) = control_and_module(ModuleKind::Arp);
        let params = ModuleState::default_for(ModuleKind::Arp).params; // 1/16, gate 100 %
        let block_sizes = [64usize, 512, 128, 1000, 333, 777, 256, 384];
        let mut transport = TransportState {
            playing: true,
            tempo: 120.0,
            pos_beats: 0.0,
            ..TransportState::default()
        };
        let total = 24_000usize;
        let mut processed = 0usize;
        let mut block_index = 0usize;
        let mut first_block = true;
        let mut onsets = Vec::new();
        while processed < total {
            let size = block_sizes[block_index % block_sizes.len()].min(total - processed);
            block_index += 1;
            let input = if first_block {
                first_block = false;
                vec![arp_note_on(0, 0, 60, 0.8), arp_note_on(0, 0, 64, 0.7)]
            } else {
                Vec::new()
            };
            for event in run_arp_block(&mut *arp, &params, transport, size, input) {
                if let MidiEvent::NoteOn { key, .. } = event {
                    onsets.push((processed + event.offset() as usize, key));
                }
            }
            processed += size;
            transport.pos_beats = processed as f64 * 120.0 / (60.0 * 48_000.0);
        }
        // C at 0, E at 6000, C at 12000, E at 18000 regardless of block boundaries.
        for (index, &(sample, key)) in onsets.iter().take(4).enumerate() {
            assert_eq!(key, if index % 2 == 0 { 60 } else { 64 });
            assert!(
                (sample as i64 - (index as i64 * 6000)).abs() <= 1,
                "step {index} landed at {sample}"
            );
        }
        // A transport jump re-anchors the grid on the new position (beat 0 fires immediately).
        transport.pos_beats = 0.0;
        let jumped = run_arp_block(&mut *arp, &params, transport, 256, Vec::new());
        assert!(
            jumped
                .iter()
                .any(|event| matches!(event, MidiEvent::NoteOn { offset: 0, .. })),
            "jump to beat 0 should resume on the grid"
        );
    }

    #[test]
    fn module_labels_and_parameter_descriptors_are_bilingual() {
        assert_eq!(ModuleKind::Filter.label_for(Language::En), "Filter");
        assert_eq!(ModuleKind::Filter.label_for(Language::Fr), "Filtre");
        assert_eq!(ModuleKind::Arp.label_for(Language::En), "Arpeggiator");
        assert_eq!(ModuleKind::Arp.label_for(Language::Fr), "Arpégiateur");
        assert_eq!(ModuleKind::Arp.id(), "arp");
        assert_eq!(ModuleKind::from_id("arp"), Some(ModuleKind::Arp));
        let arp_params = ModuleKind::Arp.parameters();
        assert_eq!(arp_params.len(), 22);
        assert!(arp_params.len() <= MODULE_MAX_PARAMETERS);
        match arp_params[2].format {
            ModuleParamFormat::Enum(labels) => {
                assert_eq!(labels.labels(Language::En).len(), 18);
                assert!(labels.labels(Language::En).contains(&"Up-><-Down Oct"));
                assert!(labels.labels(Language::En).contains(&"Random Oct Once"));
                assert_eq!(labels.labels(Language::Fr).len(), 18);
            }
            other => panic!("expected enum format, got {other:?}"),
        }
        match arp_params[3].format {
            ModuleParamFormat::Enum(labels) => {
                assert_eq!(labels.labels(Language::En).len(), 8);
                assert_eq!(labels.labels(Language::En)[7], "Random Once");
            }
            other => panic!("expected enum format, got {other:?}"),
        }
        match arp_params[4].format {
            ModuleParamFormat::Enum(labels) => {
                assert_eq!(labels.labels(Language::En).len(), 7);
                assert_eq!(labels.labels(Language::En)[6], "Fixed");
            }
            other => panic!("expected enum format, got {other:?}"),
        }
        assert_eq!(arp_params[5].format, ModuleParamFormat::Multiplier);
        assert_eq!(arp_params[17].format, ModuleParamFormat::Integer);
        assert_eq!(arp_params[18].format, ModuleParamFormat::Semitones);
        assert_eq!(
            arp_params[5].display(0.5),
            "1.00x",
            "default speed displays as 1.00x"
        );
        assert_eq!(ModuleState::default_for(ModuleKind::Arp).params.len(), 22);
        assert_eq!(
            ModuleKind::StepSequencer.label_for(Language::En),
            "Step Sequencer"
        );
        assert_eq!(
            ModuleKind::StepSequencer.label_for(Language::Fr),
            "Séquenceur pas-à-pas"
        );
        assert_eq!(ModuleKind::StepSequencer.id(), "step_sequencer");
        assert_eq!(
            ModuleKind::from_id("step_sequencer"),
            Some(ModuleKind::StepSequencer)
        );
        assert!(ModuleKind::StepSequencer.is_modulator());
        let step_params = ModuleKind::StepSequencer.parameters();
        assert_eq!(step_params.len(), 7);
        assert_eq!(step_params[5].format, ModuleParamFormat::OnOff);
        assert_eq!(step_params[6].format, ModuleParamFormat::Hertz);
        assert_eq!(step_params[1].format, ModuleParamFormat::Integer);
        assert_eq!(step_params[1].normalized_to_plain(0.0), 1.0);
        assert_eq!(step_params[1].normalized_to_plain(1.0), 64.0);
        assert_eq!(
            ModuleState::default_for(ModuleKind::StepSequencer)
                .sequencer_steps
                .len(),
            MODULE_SEQUENCER_MAX_STEPS
        );
        let utility_params = ModuleKind::Utility.parameters();
        assert_eq!(utility_params.len(), 12);
        assert_eq!(utility_params[1].format, ModuleParamFormat::Balance);
        assert_eq!(utility_params[1].display(0.5), "C");
        assert_eq!(utility_params[1].display(0.25), "L 50");
        assert_eq!(utility_params[1].display(0.75), "R 50");
        match utility_params[6].format {
            ModuleParamFormat::Enum(labels) => {
                assert_eq!(labels.labels(Language::En), &["Stereo", "Left", "Right", "Swap"]);
                assert_eq!(labels.labels(Language::Fr).len(), 4);
            }
            other => panic!("expected enum format, got {other:?}"),
        }
        assert_eq!(
            utility_params[9].display(utility_params[9].default_normalized),
            "120 Hz"
        );
        assert_eq!(ModuleState::default_for(ModuleKind::Utility).params.len(), 12);
        // MIDI CC sources use their own tag and never collide with modulator node ids.
        let cc = midi_cc_source_id(74);
        assert!(is_midi_cc_source_id(cc));
        assert!(!is_modulator_source_id(cc));
        assert_eq!(midi_cc_source_controller(cc), Some(74));
        assert_eq!(midi_cc_source_controller(modulator_source_id(7)), None);
        assert_eq!(midi_cc_source_id(200), midi_cc_source_id(72));
        assert!(!is_midi_cc_source_id(midi_cc_source_id(1) | (1 << 40)));
        // Aftertouch sources have their own tag, distinct from CCs, modulators and macros.
        let channel_at = aftertouch_source_id(false);
        let poly_at = aftertouch_source_id(true);
        assert_ne!(channel_at, poly_at);
        assert!(is_aftertouch_source_id(channel_at));
        assert!(is_aftertouch_source_id(poly_at));
        assert!(!aftertouch_source_is_poly(channel_at));
        assert!(aftertouch_source_is_poly(poly_at));
        assert!(!is_midi_cc_source_id(channel_at));
        assert!(!is_modulator_source_id(channel_at));
        assert!(!is_aftertouch_source_id(midi_cc_source_id(74)));
        assert!(!is_aftertouch_source_id(modulator_source_id(7)));
        assert!(!is_aftertouch_source_id(aftertouch_source_id(false) | (1 << 40)));
        assert!(!is_aftertouch_source_id(aftertouch_source_id(false) | 2));
        assert_eq!(
            ModuleKind::MidiSplitter.label_for(Language::En),
            "MIDI Splitter"
        );
        assert_eq!(
            ModuleKind::MidiSplitter.label_for(Language::Fr),
            "Séparateur MIDI"
        );
        let cutoff = module_parameter_descriptor(ModuleKind::Filter, 2).expect("cutoff");
        assert_eq!(cutoff.title_en, "Cutoff frequency");
        assert_eq!(cutoff.title_fr, "Fréquence de coupure");
        let filter_type = module_parameter_descriptor(ModuleKind::Filter, 1).expect("filter type");
        match filter_type.format {
            ModuleParamFormat::Enum(labels) => {
                assert_eq!(labels.labels(Language::En).len(), 15);
                for expected in [
                    "Analog",
                    "Dirty",
                    "Ladder",
                    "Digital",
                    "Notch Blend",
                    "BPN",
                    "Diode",
                    "Formant",
                    "Comb",
                    "Phaser",
                    "Spectral / Custom",
                ] {
                    assert!(labels.labels(Language::En).contains(&expected));
                }
                assert_eq!(labels.labels(Language::Fr)[4], "Analogique");
            }
            other => panic!("expected enum format, got {other:?}"),
        }
        assert_eq!(
            module_parameter_descriptor(ModuleKind::Filter, 5)
                .expect("drive")
                .title_en,
            "Drive"
        );
        assert_eq!(
            module_parameter_descriptor(ModuleKind::Filter, 8)
                .expect("transpose")
                .format,
            ModuleParamFormat::Semitones
        );
        let waveform = module_parameter_descriptor(ModuleKind::Lfo, 1).expect("waveform");
        match waveform.format {
            ModuleParamFormat::Enum(labels) => {
                assert_eq!(labels.labels(Language::En).len(), 7);
                assert_eq!(labels.labels(Language::En)[0], "Sine");
                assert_eq!(labels.labels(Language::En)[3], "Saw Down (Reverse Ramp)");
                assert_eq!(labels.labels(Language::En)[6], "Smooth Random / Noise");
                assert_eq!(labels.labels(Language::Fr)[0], "Sinus");
                assert_eq!(labels.labels(Language::Fr)[3], "Dent de scie descendante");
            }
            other => panic!("expected enum format, got {other:?}"),
        }
        let division = module_parameter_descriptor(ModuleKind::Lfo, 4).expect("division");
        match division.format {
            ModuleParamFormat::Enum(labels) => {
                assert_eq!(labels.labels(Language::En).len(), 19);
                assert_eq!(labels.labels(Language::En)[12], "1 bar.");
                assert_eq!(labels.labels(Language::En)[13], "1/32");
                assert_eq!(labels.labels(Language::En)[14], "1/64");
                assert_eq!(labels.labels(Language::En)[15], "1/32.");
                assert_eq!(labels.labels(Language::En)[16], "1/64.");
                assert_eq!(labels.labels(Language::En)[17], "1/32T");
                assert_eq!(labels.labels(Language::En)[18], "1/64T");
            }
            other => panic!("expected enum format, got {other:?}"),
        }
    }

    #[test]
    fn mid_side_splitter_exposes_stereo_input_and_named_stereo_outputs() {
        let kind = ModuleKind::MidSideSplitter;
        assert_eq!(kind.id(), "mid_side_splitter");
        assert_eq!(ModuleKind::from_id("mid_side_splitter"), Some(kind));
        assert_eq!(kind.canonical_label(), "Mid/Side Splitter");
        assert_eq!(kind.label_for(Language::En), "Mid/Side Splitter");
        assert_eq!(kind.label_for(Language::Fr), "Séparateur Mid/Side");
        assert_eq!(kind.category_label(), "Audio");
        assert!(!kind.is_modulator());
        assert!(kind.parameters().is_empty());
        let ports = kind.ports();
        assert_eq!(ports.audio_inputs, &[2]);
        assert_eq!(ports.audio_outputs, &[2, 2]);
        assert_eq!(ports.midi_inputs, 0);
        assert_eq!(ports.midi_outputs, 0);
        assert!(ModuleKind::ALL.contains(&kind));
        let state = ModuleState::default_for(kind);
        assert!(state.params.is_empty());
    }

    #[test]
    fn mid_side_splitter_computes_mid_and_side_on_both_stereo_outputs() {
        let (_control, mut splitter) = control_and_module(ModuleKind::MidSideSplitter);
        let left = [0.5f32, 1.0, -0.25, 0.0];
        let right = [0.25f32, -0.5, 0.75, 0.0];
        let input_channels: [&[f32]; 2] = [&left, &right];
        let inputs = [AudioInputBus {
            channels: &input_channels,
        }];
        let mut mid_l = vec![0.0f32; 4];
        let mut mid_r = vec![0.0f32; 4];
        let mut side_l = vec![0.0f32; 4];
        let mut side_r = vec![0.0f32; 4];
        let mut outputs = [
            AudioOutputBus {
                channels: &mut [mid_l.as_mut_slice(), mid_r.as_mut_slice()],
            },
            AudioOutputBus {
                channels: &mut [side_l.as_mut_slice(), side_r.as_mut_slice()],
            },
        ];
        let mut context = ModuleProcessContext {
            transport: TransportState::default(),
            sample_rate: 48_000.0,
            num_samples: 4,
            parameters: &[],
            inputs: &inputs,
            outputs: &mut outputs,
            midi_in: &[],
            midi_out: &mut [],
        };
        assert!(splitter.process(&mut context));
        let expected_mid = [0.75f32, 0.5, 0.5, 0.0];
        let expected_side = [0.25f32, 1.5, -1.0, 0.0];
        assert_eq!(mid_l, expected_mid);
        assert_eq!(mid_r, expected_mid);
        assert_eq!(side_l, expected_side);
        assert_eq!(side_r, expected_side);
    }

    #[test]
    fn mid_side_splitter_handles_missing_channels_zero_blocks_and_invalid_values() {
        let (_control, mut splitter) = control_and_module(ModuleKind::MidSideSplitter);
        // Missing right channel behaves as silence: Mid = L, Side = L.
        let left = [0.25f32, -0.75];
        let input_channels: [&[f32]; 1] = [&left];
        let inputs = [AudioInputBus {
            channels: &input_channels,
        }];
        let mut mid = vec![0.0f32; 2];
        let mut side = vec![0.0f32; 2];
        {
            let mut outputs = [
                AudioOutputBus {
                    channels: &mut [mid.as_mut_slice()],
                },
                AudioOutputBus {
                    channels: &mut [side.as_mut_slice()],
                },
            ];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 2,
                parameters: &[],
                inputs: &inputs,
                outputs: &mut outputs,
                midi_in: &[],
                midi_out: &mut [],
            };
            assert!(splitter.process(&mut context));
        }
        assert_eq!(mid, vec![0.25, -0.75]);
        assert_eq!(side, vec![0.25, -0.75]);

        // Zero-length blocks are accepted without touching the buffers.
        {
            let mut outputs = [
                AudioOutputBus {
                    channels: &mut [mid.as_mut_slice()],
                },
                AudioOutputBus {
                    channels: &mut [side.as_mut_slice()],
                },
            ];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 0,
                parameters: &[],
                inputs: &inputs,
                outputs: &mut outputs,
                midi_in: &[],
                midi_out: &mut [],
            };
            assert!(splitter.process(&mut context));
        }
        assert_eq!(mid, vec![0.25, -0.75]);
        assert_eq!(side, vec![0.25, -0.75]);

        // NaN and denormal inputs are sanitized to silence on both outputs.
        let bad_left = [f32::NAN, f32::from_bits(1)];
        let bad_right = [0.0f32, 0.0];
        let input_channels: [&[f32]; 2] = [&bad_left, &bad_right];
        let inputs = [AudioInputBus {
            channels: &input_channels,
        }];
        let mut bad_mid = vec![1.0f32; 2];
        let mut bad_side = vec![1.0f32; 2];
        {
            let mut outputs = [
                AudioOutputBus {
                    channels: &mut [bad_mid.as_mut_slice()],
                },
                AudioOutputBus {
                    channels: &mut [bad_side.as_mut_slice()],
                },
            ];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 2,
                parameters: &[],
                inputs: &inputs,
                outputs: &mut outputs,
                midi_in: &[],
                midi_out: &mut [],
            };
            assert!(splitter.process(&mut context));
        }
        assert_eq!(bad_mid, vec![0.0, 0.0]);
        assert_eq!(bad_side, vec![0.0, 0.0]);
    }

    #[test]
    fn lfo_polarity_modes_indicate_direction_and_apply_depth_once() {
        // Pure mapping: at centre phase (wave = 0) the three choices point down, stay centred
        // or point up; at full depth Positive stays in 0.5..=1, Negative in 0..=0.5 and Centered
        // spans the whole 0..=1 range.
        let depth = 0.5;
        assert!((lfo_polarity_output(0, 0.0, depth) - 0.375).abs() < 1e-6);
        assert!((lfo_polarity_output(1, 0.0, depth) - 0.5).abs() < 1e-6);
        assert!((lfo_polarity_output(2, 0.0, depth) - 0.625).abs() < 1e-6);
        for wave in [-1.0f32, -0.25, 0.0, 0.5, 1.0] {
            let negative = lfo_polarity_output(0, wave, 1.0);
            let centered = lfo_polarity_output(1, wave, 1.0);
            let positive = lfo_polarity_output(2, wave, 1.0);
            assert!((0.0..=0.5).contains(&negative), "negative: {negative}");
            assert!((0.0..=1.0).contains(&centered), "centered: {centered}");
            assert!((0.5..=1.0).contains(&positive), "positive: {positive}");
        }
        assert!((lfo_polarity_output(0, 1.0, 1.0)).abs() < 1e-6);
        assert!((lfo_polarity_output(1, 1.0, 1.0) - 1.0).abs() < 1e-6);
        assert!((lfo_polarity_output(2, 1.0, 1.0) - 1.0).abs() < 1e-6);
        assert!((lfo_polarity_output(0, -1.0, 1.0) - 0.5).abs() < 1e-6);
        assert!((lfo_polarity_output(1, -1.0, 1.0)).abs() < 1e-6);
        assert!((lfo_polarity_output(2, -1.0, 1.0) - 0.5).abs() < 1e-6);

        let (control, mut lfo) = control_and_module(ModuleKind::Lfo);
        let mut params = ModuleState::default_for(ModuleKind::Lfo).params;
        params[0] = 4.0 / 6.0; // square: +1 at phase 0
        params[4] = 0.0; // start phase
        params[5] = 0.5; // 50 % depth
        let midi_in: &[Vec<MidiEvent>] = &[];
        let run_sample = |lfo: &mut Box<dyn BuiltinModule>, params: &[f32]| {
            let mut outputs: [AudioOutputBus<'_>; 0] = [];
            let mut midi_out: [Vec<MidiEvent>; 0] = [];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 1,
                parameters: params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out: &mut midi_out,
            };
            assert!(lfo.process(&mut context));
        };
        params[6] = 0.0; // Negative
        lfo.all_notes_off();
        run_sample(&mut lfo, &params);
        let negative = control.modulation();
        assert!((negative - 0.25).abs() < 1e-4, "negative depth once: {negative}");
        params[6] = 0.5; // Centered
        lfo.all_notes_off();
        run_sample(&mut lfo, &params);
        let centered = control.modulation();
        assert!((centered - 0.75).abs() < 1e-4, "centered depth once: {centered}");
        params[6] = 1.0; // Positive
        lfo.all_notes_off();
        run_sample(&mut lfo, &params);
        let positive = control.modulation();
        assert!((positive - 0.75).abs() < 1e-4, "positive depth once: {positive}");

        // At wave -1 (square second half) Positive and Negative sit at the 0.5 centre while
        // Centered reaches the bottom of its range.
        params[4] = 0.5;
        control.set_parameter(5, 0.5);
        lfo.all_notes_off();
        params[6] = 1.0;
        run_sample(&mut lfo, &params);
        assert!((control.modulation() - 0.5).abs() < 1e-4);
        params[6] = 0.5;
        lfo.all_notes_off();
        run_sample(&mut lfo, &params);
        assert!((control.modulation() - 0.25).abs() < 1e-4);
        params[6] = 0.0;
        lfo.all_notes_off();
        run_sample(&mut lfo, &params);
        assert!((control.modulation() - 0.5).abs() < 1e-4);

        let three_four = TransportState {
            time_sig_numerator: 3,
            time_sig_denominator: 4,
            ..TransportState::default()
        };
        assert_eq!(division_beats(4, &three_four), 3.0);
        assert_eq!(division_beats(12, &three_four), 4.5);
        let six_eight = TransportState {
            time_sig_numerator: 6,
            time_sig_denominator: 8,
            ..TransportState::default()
        };
        assert_eq!(division_beats(4, &six_eight), 3.0);
    }

    #[test]
    fn module_state_nan_parameters_fall_back_to_descriptor_defaults() {
        let mut state = ModuleState::default_for(ModuleKind::Utility);
        let gain_default = state.params[0];
        state.params[0] = f32::NAN;
        state.params[1] = f32::INFINITY;
        let sanitized = state.sanitized();
        assert_eq!(sanitized.params[0], gain_default);
        assert_eq!(sanitized.params[1], 0.5);
    }

    #[test]
    fn wavetable_generator_is_polyphonic_and_releases_all_voices() {
        let mut state = ModuleState::default_for(ModuleKind::Wavetable);
        let voices = module_parameter_descriptor(ModuleKind::Wavetable, 6)
            .expect("unison voices descriptor");
        assert_eq!(voices.step_count, 15);
        assert_eq!(voices.min_plain, 1.0);
        assert_eq!(voices.max_plain, 16.0);
        state.params[5] = 1.0;
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = WavetableModule::new(control);
        module.configure(48_000.0, 128).expect("configure");
        let params = state.params.clone();
        let note_on = |key: u8| MidiEvent::NoteOn {
            offset: 0,
            channel: 0,
            key,
            velocity: 0.8,
            note_id: None,
        };
        let midi_in = vec![vec![note_on(60), note_on(64), note_on(67)]];
        let mut midi_out: [Vec<MidiEvent>; 0] = [];
        let mut left = vec![0.0f32; 128];
        let mut right = vec![0.0f32; 128];
        {
            let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
            let mut outputs = [AudioOutputBus {
                channels: &mut channels,
            }];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 128,
                parameters: &params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in: &midi_in,
                midi_out: &mut midi_out,
            };
            assert!(module.process(&mut context));
        }
        assert_eq!(
            module.voices.iter().filter(|voice| voice.active).count(),
            3,
            "three simultaneous notes must allocate three voices"
        );
        assert!(left.iter().any(|sample| sample.abs() > 0.001));

        let midi_off = vec![vec![
            MidiEvent::NoteOff { offset: 0, channel: 0, key: 60, velocity: 0.0, note_id: None },
            MidiEvent::NoteOff { offset: 0, channel: 0, key: 64, velocity: 0.0, note_id: None },
            MidiEvent::NoteOff { offset: 0, channel: 0, key: 67, velocity: 0.0, note_id: None },
        ]];
        for _ in 0..40 {
            let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
            let mut outputs = [AudioOutputBus {
                channels: &mut channels,
            }];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 128,
                parameters: &params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in: &midi_off,
                midi_out: &mut midi_out,
            };
            assert!(module.process(&mut context));
        }
        assert_eq!(
            module.voices.iter().filter(|voice| voice.active).count(),
            0,
            "every released voice must become inactive"
        );
        assert!(left.iter().all(|sample| sample.abs() < 1e-5));
    }

    #[test]
    fn wavetable_amplitude_vca_envelope_velocity_gain_and_mode() {
        fn process_block(
            module: &mut WavetableModule,
            params: &[f32],
            midi_in: &[Vec<MidiEvent>],
            block: usize,
        ) -> f32 {
            let mut left = vec![0.0f32; block];
            let mut right = vec![0.0f32; block];
            let mut midi_out: [Vec<MidiEvent>; 0] = [];
            let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
            let mut outputs = [AudioOutputBus {
                channels: &mut channels,
            }];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: block,
                parameters: params,
                inputs: &[],
                outputs: &mut outputs,
                midi_in,
                midi_out: &mut midi_out,
            };
            assert!(module.process(&mut context));
            left.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()))
        }

        let silence: Vec<Vec<MidiEvent>> = Vec::new();
        let note_on = |velocity: f32| {
            vec![vec![MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key: 69,
                velocity,
                note_id: None,
            }]]
        };
        let note_off = vec![vec![MidiEvent::NoteOff {
            offset: 0,
            channel: 0,
            key: 69,
            velocity: 0.0,
            note_id: None,
        }]];

        // Descriptor range and defaults for the fourth (amplitude/VCA) storey.
        assert_eq!(WAVETABLE_PARAMS.len(), 16);
        assert!(module_parameter_descriptor(ModuleKind::Wavetable, 10).is_some());
        assert!(module_parameter_descriptor(ModuleKind::Wavetable, 16).is_some());

        // Envelope stages: attack rises, decay falls to sustain, release fades to silence.
        let mut state = ModuleState::default_for(ModuleKind::Wavetable);
        state.params[9] = WAVETABLE_PARAMS[9].plain_to_normalized(0.01); // Attack 10 ms
        state.params[10] = WAVETABLE_PARAMS[10].plain_to_normalized(0.02); // Decay 20 ms
        state.params[11] = 0.5; // Sustain 50 %
        state.params[12] = WAVETABLE_PARAMS[12].plain_to_normalized(0.02); // Release 20 ms
        state.params[13] = 1.0; // Velocity sensitivity 100 %
        state.params[14] = WAVETABLE_PARAMS[14].plain_to_normalized(0.0); // Gain 0 dB
        state.params[15] = 1.0; // Digital EG
        let params = state.params.clone();
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = WavetableModule::new(control);
        module.configure(48_000.0, 128).expect("configure");
        let _ = process_block(&mut module, &params, &note_on(1.0), 64);
        assert!(module.voices[0].active);
        assert!(module.voices[0].envelope > 0.05 && module.voices[0].envelope < 0.5);
        assert_eq!(module.voices[0].stage, WavetableAmpStage::Attack);
        for _ in 0..7 {
            let _ = process_block(&mut module, &params, &silence, 64);
        }
        assert!(module.voices[0].envelope > 0.9);
        assert_eq!(module.voices[0].stage, WavetableAmpStage::Decay);
        for _ in 0..16 {
            let _ = process_block(&mut module, &params, &silence, 64);
        }
        assert_eq!(module.voices[0].stage, WavetableAmpStage::Sustain);
        assert!((module.voices[0].envelope - 0.5).abs() < 1e-3);
        let _ = process_block(&mut module, &params, &note_off, 64);
        assert_eq!(module.voices[0].stage, WavetableAmpStage::Release);
        assert!(module.voices[0].active && module.voices[0].envelope < 0.5);
        for _ in 0..20 {
            let _ = process_block(&mut module, &params, &silence, 64);
        }
        assert!(
            !module.voices[0].active,
            "release must fade the voice to silence"
        );

        // Analog vs Digital EG: the analog exponential attack rises faster at half time.
        let mut analog = ModuleState::default_for(ModuleKind::Wavetable);
        analog.params[9] = WAVETABLE_PARAMS[9].plain_to_normalized(0.1);
        analog.params[11] = 1.0;
        analog.params[15] = 0.0; // Analog EG
        let analog_params = analog.params.clone();
        let mut analog_module = WavetableModule::new(Arc::new(ModuleControl::new(&analog)));
        analog_module.configure(48_000.0, 128).expect("configure");
        let _ = process_block(&mut analog_module, &analog_params, &note_on(1.0), 64);
        for _ in 0..39 {
            let _ = process_block(&mut analog_module, &analog_params, &silence, 64);
        }
        let mut digital = ModuleState::default_for(ModuleKind::Wavetable);
        digital.params[9] = WAVETABLE_PARAMS[9].plain_to_normalized(0.1);
        digital.params[11] = 1.0;
        digital.params[15] = 1.0; // Digital EG
        let digital_params = digital.params.clone();
        let mut digital_module = WavetableModule::new(Arc::new(ModuleControl::new(&digital)));
        digital_module.configure(48_000.0, 128).expect("configure");
        let _ = process_block(&mut digital_module, &digital_params, &note_on(1.0), 64);
        for _ in 0..39 {
            let _ = process_block(&mut digital_module, &digital_params, &silence, 64);
        }
        assert!(
            analog_module.voices[0].envelope > digital_module.voices[0].envelope + 0.2,
            "analog attack should rise faster than linear: analog={} digital={}",
            analog_module.voices[0].envelope,
            digital_module.voices[0].envelope
        );

        // Velocity sensitivity and amp gain scale the VCA output.
        let render_peak = |velocity: f32, velocity_sensitivity: f32, gain: f32| -> f32 {
            let mut state = ModuleState::default_for(ModuleKind::Wavetable);
            state.params[9] = 0.0; // fastest attack (1 ms)
            state.params[10] = 0.0;
            state.params[11] = 1.0; // no decay
            state.params[12] = 0.0;
            state.params[13] = velocity_sensitivity;
            state.params[14] = gain;
            state.params[15] = 1.0;
            let params = state.params.clone();
            let mut module =
                WavetableModule::new(Arc::new(ModuleControl::new(&state)));
            module.configure(48_000.0, 128).expect("configure");
            let mut peak = process_block(&mut module, &params, &note_on(velocity), 64);
            for _ in 0..63 {
                peak = peak.max(process_block(&mut module, &params, &silence, 64));
            }
            peak
        };
        let full_velocity = render_peak(1.0, 1.0, 0.833_333_3);
        let soft_velocity = render_peak(0.25, 1.0, 0.833_333_3);
        assert!(full_velocity > 0.005);
        assert!(
            (soft_velocity / full_velocity - 0.25).abs() < 0.02,
            "velocity 0.25 at 100 % sensitivity should scale amplitude by 0.25: {} / {}",
            soft_velocity,
            full_velocity
        );
        let flat_velocity = render_peak(0.25, 0.0, 0.833_333_3);
        assert!(
            (flat_velocity / full_velocity - 1.0).abs() < 0.02,
            "0 % velocity sensitivity must ignore velocity"
        );
        let half_gain = render_peak(1.0, 1.0, 0.75); // -6 dB
        assert!(
            (half_gain / full_velocity - 0.5).abs() < 0.03,
            "-6 dB amp gain should halve amplitude: {} / {}",
            half_gain,
            full_velocity
        );
    }

    #[test]
    fn wavetable_theme_color_round_trips_and_clears_for_non_wavetable() {
        let mut state = ModuleState::default_for(ModuleKind::Wavetable);
        assert_eq!(state.theme_color, None);
        state.theme_color = Some([46, 230, 107]);
        let control = ModuleControl::new(&state);
        assert_eq!(control.theme_color(), Some([46, 230, 107]));
        assert_eq!(control.state().theme_color, Some([46, 230, 107]));
        let mut updated = state.clone();
        updated.theme_color = Some([0, 212, 255]);
        assert!(control.set_state(&updated));
        assert_eq!(control.theme_color(), Some([0, 212, 255]));
        assert_eq!(control.state().theme_color, Some([0, 212, 255]));
        let mut other = ModuleState::default_for(ModuleKind::Lfo);
        other.theme_color = Some([1, 2, 3]);
        assert_eq!(other.sanitized().theme_color, None);
    }

    // ---- Oscillator / Sampler / Granular ------------------------------------------------------

    fn stereo_block(module: &mut dyn BuiltinModule, params: &[f32], midi: &[Vec<MidiEvent>], size: usize) -> (Vec<f32>, Vec<f32>) {
        let mut left = vec![0.0f32; size];
        let mut right = vec![0.0f32; size];
        let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
        let mut outputs = [AudioOutputBus {
            channels: &mut channels,
        }];
        let mut midi_out: [Vec<MidiEvent>; 0] = [];
        let mut context = ModuleProcessContext {
            transport: TransportState::default(),
            sample_rate: 48_000.0,
            num_samples: size,
            parameters: params,
            inputs: &[],
            outputs: &mut outputs,
            midi_in: midi,
            midi_out: &mut midi_out,
        };
        assert!(module.process(&mut context));
        (left, right)
    }

    fn peak_of(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()))
    }

    fn zero_crossings(samples: &[f32]) -> usize {
        samples
            .windows(2)
            .filter(|pair| (pair[0] <= 0.0 && pair[1] > 0.0) || (pair[0] >= 0.0 && pair[1] < 0.0))
            .count()
    }

    fn write_test_sample(tag: &str, frames: usize) -> std::path::PathBuf {
        let left: Vec<f32> = (0..frames)
            .map(|index| {
                let t = index as f32 / 48_000.0;
                (std::f32::consts::TAU * 220.0 * t).sin() * 0.75
                    + (std::f32::consts::TAU * 660.0 * t).sin() * 0.2
            })
            .collect();
        let right = left.clone();
        let bytes = sample::encode_wav_16(&left, &right, 48_000);
        let path = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("{tag}-{}.wav", std::process::id()));
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, bytes).expect("write test sample");
        path
    }

    #[test]
    fn new_generators_expose_ports_parameters_and_defaults() {
        for kind in [ModuleKind::Oscillator, ModuleKind::Sampler, ModuleKind::Granular] {
            let params = kind.parameters();
            assert!(!params.is_empty());
            assert!(params.len() <= MODULE_MAX_PARAMETERS);
            let state = ModuleState::default_for(kind);
            assert_eq!(state.params.len(), params.len());
            assert_eq!(state.sanitized().params.len(), params.len());
            let ports = kind.ports();
            assert_eq!(ports.audio_outputs, &[2]);
            assert_eq!(ports.audio_inputs, &[2]);
        }
        assert_eq!(ModuleKind::Oscillator.ports().midi_inputs, 1);
        assert_eq!(ModuleKind::Sampler.ports().midi_inputs, 1);
        assert_eq!(ModuleKind::Granular.ports().midi_inputs, 1);
        assert_eq!(ModuleKind::Oscillator.id(), "oscillator");
        assert_eq!(ModuleKind::Sampler.id(), "sampler");
        assert_eq!(ModuleKind::Granular.id(), "granular");
        assert_eq!(ModuleKind::from_id("oscillator"), Some(ModuleKind::Oscillator));
        assert_eq!(ModuleKind::from_id("sampler"), Some(ModuleKind::Sampler));
        assert_eq!(ModuleKind::from_id("granular"), Some(ModuleKind::Granular));
        // Root note and note-range parameters display note names with octave (C4 = MIDI 60).
        assert_eq!(midi_note_name(60), "C4");
        assert_eq!(midi_note_name(61), "C#4");
        assert_eq!(midi_note_name(62), "D4");
        assert_eq!(midi_note_name(50), "D3");
        let root = module_parameter_descriptor(ModuleKind::Sampler, 11).expect("root note");
        assert_eq!(root.display(root.default_normalized), "C4");
        assert_eq!(
            root.display(root.plain_to_normalized(66.0)),
            "F#4"
        );
        // The sample path is only kept for sample-based modules.
        let mut state = ModuleState::default_for(ModuleKind::Sampler);
        state.sample = "C:/samples/kick.wav".to_string();
        let mut state = state.sanitized();
        assert_eq!(state.sample, "C:/samples/kick.wav");
        assert_eq!(state.samples[0], "C:/samples/kick.wav");
        state.samples[3] = "C:/samples/snare.wav".to_string();
        assert_eq!(state.samples[3], "C:/samples/snare.wav");
        state.kind = ModuleKind::Lfo;
        let state = state.sanitized();
        assert!(state.sample.is_empty());
        assert!(state.samples.iter().all(String::is_empty));
    }

    #[test]
    fn fm_synth_exposes_parameters_defaults_and_algorithm_topologies() {
        let kind = ModuleKind::FmSynth;
        assert_eq!(kind.id(), "fm_synth");
        assert_eq!(ModuleKind::from_id("fm_synth"), Some(kind));
        assert_eq!(kind.label_for(Language::En), "FM Synth");
        assert_eq!(kind.label_for(Language::Fr), "FM Synth");
        assert_eq!(kind.category_label(), tr("Generator", "Générateur"));
        let ports = kind.ports();
        assert!(ports.audio_inputs.is_empty());
        assert_eq!(ports.audio_outputs, &[2]);
        assert_eq!(ports.midi_inputs, 1);
        assert_eq!(ports.midi_outputs, 0);
        let params = kind.parameters();
        assert_eq!(params.len(), 67);
        assert!(params.len() <= MODULE_MAX_PARAMETERS);
        let state = ModuleState::default_for(kind);
        assert_eq!(state.params.len(), params.len());
        assert_eq!(state.sanitized().params.len(), params.len());
        let algorithm = module_parameter_descriptor(kind, FM_PARAM_ALGORITHM).expect("algorithm");
        match algorithm.format {
            ModuleParamFormat::Enum(labels) => {
                assert_eq!(labels.labels(Language::En).len(), FM_ALGORITHM_COUNT);
                assert_eq!(labels.labels(Language::Fr).len(), FM_ALGORITHM_COUNT);
                assert_eq!(labels.labels(Language::En)[FM_CUSTOM_ALGORITHM_INDEX], "Custom");
                assert_eq!(
                    labels.labels(Language::Fr)[FM_CUSTOM_ALGORITHM_INDEX],
                    "Personnalisé"
                );
            }
            other => panic!("expected enum format, got {other:?}"),
        }
        assert_eq!(
            fm_custom_order([0, 1, 2, 4]),
            Some([3, 2, 1, 0]),
            "default custom chain 4 -> 3 -> 2 -> 1"
        );
        assert_eq!(fm_custom_order([2, 1, 0, 0]), None, "cycle must be rejected");
        for (op, expected) in ["1.00x", "2.00x", "1.00x", "3.00x"].into_iter().enumerate() {
            let descriptor =
                module_parameter_descriptor(kind, fm_operator_parameter_id(op, FM_OP_RATIO))
                    .expect("ratio");
            assert_eq!(descriptor.display(descriptor.default_normalized), expected);
        }
        for op in 0..FM_OPERATOR_COUNT {
            let descriptor =
                module_parameter_descriptor(kind, fm_operator_waveform_id(op)).expect("waveform");
            assert_eq!(descriptor.step_count, (FM_WAVEFORM_COUNT - 1) as i32);
            assert_eq!(descriptor.display(descriptor.default_normalized), "Sine");
            match descriptor.format {
                ModuleParamFormat::Enum(labels) => {
                    assert_eq!(labels.labels(Language::En).len(), FM_WAVEFORM_COUNT);
                    assert_eq!(labels.labels(Language::Fr).len(), FM_WAVEFORM_COUNT);
                    assert_eq!(labels.labels(Language::En)[1], "Parabol");
                    assert_eq!(labels.labels(Language::En)[31], "TX Wave 8");
                    assert_eq!(labels.labels(Language::Fr)[31], "Onde TX 8");
                }
                other => panic!("expected enum format, got {other:?}"),
            }
        }
        for (index, algorithm) in FM_ALGORITHMS.iter().enumerate() {
            let mut seen = [false; FM_OPERATOR_COUNT];
            for &op in &algorithm.order {
                let op = op as usize;
                assert!(op < FM_OPERATOR_COUNT, "algorithm {index}: bad operator");
                assert!(!seen[op], "algorithm {index}: operator {op} evaluated twice");
                seen[op] = true;
            }
            assert!(seen.iter().all(|seen| *seen));
            assert_ne!(algorithm.carriers & 0b1111, 0, "algorithm {index}: no carrier");
            for &(from, to) in algorithm.edges {
                let from_index = algorithm
                    .order
                    .iter()
                    .position(|&op| op == from)
                    .expect("modulator in order");
                let to_index = algorithm
                    .order
                    .iter()
                    .position(|&op| op == to)
                    .expect("target in order");
                assert!(
                    from_index < to_index,
                    "algorithm {index}: modulator {from} evaluated after target {to}"
                );
                assert!(
                    algorithm.depth[from as usize] > algorithm.depth[to as usize],
                    "algorithm {index}: invalid diagram depth"
                );
            }
        }
        // Theme color is preserved for FM Synth and cleared for non-generator modules.
        let mut state = ModuleState::default_for(kind);
        state.theme_color = Some([255, 214, 64]);
        let control = ModuleControl::new(&state);
        assert_eq!(control.theme_color(), Some([255, 214, 64]));
        assert_eq!(control.state().theme_color, Some([255, 214, 64]));
        let mut other = ModuleState::default_for(ModuleKind::Lfo);
        other.theme_color = Some([1, 2, 3]);
        assert_eq!(other.sanitized().theme_color, None);
    }

    #[test]
    fn fm_synth_preset_algorithms_are_distinct_and_alg1_differs_from_alg2() {
        for (i, left_algorithm) in FM_ALGORITHMS.iter().enumerate() {
            for (j, right_algorithm) in FM_ALGORITHMS.iter().enumerate().skip(i + 1) {
                let mut left: Vec<(u8, u8)> = left_algorithm.edges.to_vec();
                let mut right: Vec<(u8, u8)> = right_algorithm.edges.to_vec();
                left.sort_unstable();
                right.sort_unstable();
                assert!(
                    left != right || left_algorithm.carriers != right_algorithm.carriers,
                    "preset algorithms {} and {} must have distinct topologies",
                    i + 1,
                    j + 1
                );
            }
        }
        assert!(
            FM_ALGORITHMS[1].edges.contains(&(2, 0)),
            "Alg 2 must keep its 3 -> 1 branch"
        );
        let state = ModuleState::default_for(ModuleKind::FmSynth);
        let note = [vec![fm_note_on(0, 69, 1.0)]];
        let render_alg = |index: usize| -> Vec<f32> {
            let mut params = state.params.clone();
            params[FM_PARAM_ALGORITHM as usize - 1] =
                index as f32 / (FM_ALGORITHM_COUNT - 1) as f32;
            let control = Arc::new(ModuleControl::new(&state));
            let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
            module.configure(48_000.0, 512).expect("configure");
            stereo_block(&mut *module, &params, &note, 4096).0
        };
        let alg1 = render_alg(0);
        let alg2 = render_alg(1);
        let diff = alg1
            .iter()
            .zip(alg2.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            diff > 1e-2,
            "Alg 1 and Alg 2 must sound different (diff {diff})"
        );
    }

    fn fm_note_on(offset: u32, key: u8, velocity: f32) -> MidiEvent {
        MidiEvent::NoteOn {
            offset,
            channel: 0,
            key,
            velocity,
            note_id: None,
        }
    }

    fn fm_note_off(offset: u32, key: u8) -> MidiEvent {
        MidiEvent::NoteOff {
            offset,
            channel: 0,
            key,
            velocity: 0.0,
            note_id: None,
        }
    }

    #[test]
    fn fm_synth_generates_fm_harmonics_polyphony_and_release() {
        let state = ModuleState::default_for(ModuleKind::FmSynth);
        // Pure carrier 1: mute operators 2..4 and feedback, use algorithm 1 (only OP1 is a carrier).
        let mut params = state.params.clone();
        params[FM_PARAM_FEEDBACK as usize - 1] = 0.0;
        params[FM_PARAM_VELOCITY as usize - 1] = 0.0;
        params[fm_operator_parameter_id(0, FM_OP_LEVEL) as usize - 1] = 1.0;
        for op in 1..FM_OPERATOR_COUNT {
            params[fm_operator_parameter_id(op, FM_OP_LEVEL) as usize - 1] = 0.0;
        }
        let note = [vec![fm_note_on(0, 69, 1.0)]];
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        module.configure(48_000.0, 512).expect("configure");
        let (left_pure, _) = stereo_block(&mut *module, &params, &note, 4096);
        let pure_peak = peak_of(&left_pure);
        assert!(pure_peak > 0.2, "pure carrier should be audible: {pure_peak}");
        assert!(left_pure.iter().all(|sample| sample.is_finite()));
        let pure_crossings = zero_crossings(&left_pure);
        assert!(
            (70..=82).contains(&pure_crossings),
            "pure 440 Hz carrier zero crossings: {pure_crossings}"
        );

        // Pitch bend: full bend with a 12-semitone range shifts up one octave.
        let mut bend_params = params.clone();
        bend_params[FM_PARAM_BEND as usize - 1] = 12.0 / 24.0;
        let bend_events = [vec![
            fm_note_on(0, 69, 1.0),
            MidiEvent::PitchBend {
                offset: 0,
                channel: 0,
                value: 16_383,
            },
        ]];
        let control = Arc::new(ModuleControl::new(&state));
        let mut bent = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        bent.configure(48_000.0, 512).expect("configure");
        let (bent_left, _) = stereo_block(&mut *bent, &bend_params, &bend_events, 4096);
        let bend_ratio = zero_crossings(&bent_left) as f32 / pure_crossings.max(1) as f32;
        assert!(
            (bend_ratio - 2.0).abs() < 0.2,
            "bent carrier zero-crossing ratio {bend_ratio}"
        );

        // Add operator 2 as a modulator of OP1 (algorithm 1: 4 -> 3 -> 2 -> 1).
        let mut fm_params = params.clone();
        fm_params[fm_operator_parameter_id(1, FM_OP_LEVEL) as usize - 1] = 0.8;
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        module.configure(48_000.0, 512).expect("configure");
        let (left_fm, _) = stereo_block(&mut *module, &fm_params, &note, 4096);
        let fm_crossings = zero_crossings(&left_fm);
        assert!(
            fm_crossings > pure_crossings + 10,
            "FM should add harmonics: {fm_crossings} vs {pure_crossings}"
        );
        assert!(peak_of(&left_fm) > 0.1 && left_fm.iter().all(|sample| sample.is_finite()));

        // Polyphony: two notes produce more energy than one.
        let single = [vec![fm_note_on(0, 60, 1.0)]];
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        module.configure(48_000.0, 512).expect("configure");
        let (single_left, _) = stereo_block(&mut *module, &fm_params, &single, 4096);
        let single_energy: f32 = single_left.iter().map(|sample| sample * sample).sum();
        let two = [vec![fm_note_on(0, 60, 1.0), fm_note_on(0, 64, 1.0)]];
        let (two_left, _) = stereo_block(&mut *module, &fm_params, &two, 4096);
        let two_energy: f32 = two_left.iter().map(|sample| sample * sample).sum();
        assert!(
            two_energy > single_energy * 1.2,
            "two notes should sound together: {two_energy} vs {single_energy}"
        );

        // Note-off releases every voice (default release 200 ms).
        let mut midi = [vec![fm_note_off(0, 60), fm_note_off(0, 64)]];
        let mut last_peak = 0.0f32;
        let mut last_block = Vec::new();
        for _ in 0..6 {
            let (block, _) = stereo_block(&mut *module, &fm_params, &midi, 4096);
            last_peak = peak_of(&block);
            last_block = block;
            midi = [Vec::new()];
        }
        assert!(last_block.iter().all(|sample| sample.is_finite()));
        assert!(
            last_peak < 1e-4,
            "voices must be silent after release: {last_peak}"
        );
        assert_eq!(
            control.parameter(FM_PARAM_LEVEL),
            control.state().parameter(FM_PARAM_LEVEL)
        );
    }

    #[test]
    fn fm_synth_operator_waveforms_are_audible_distinct_and_selectable() {
        let state = ModuleState::default_for(ModuleKind::FmSynth);
        let note = [vec![fm_note_on(0, 69, 1.0)]];
        let mut rendered: Vec<Vec<f32>> = Vec::new();
        for waveform in 0..FM_WAVEFORM_COUNT {
            let mut params = state.params.clone();
            params[FM_PARAM_FEEDBACK as usize - 1] = 0.0;
            params[FM_PARAM_VELOCITY as usize - 1] = 0.0;
            params[fm_operator_parameter_id(0, FM_OP_LEVEL) as usize - 1] = 1.0;
            for op in 1..FM_OPERATOR_COUNT {
                params[fm_operator_parameter_id(op, FM_OP_LEVEL) as usize - 1] = 0.0;
            }
            params[fm_operator_waveform_id(0) as usize - 1] =
                waveform as f32 / (FM_WAVEFORM_COUNT - 1) as f32;
            let control = Arc::new(ModuleControl::new(&state));
            let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
            module.configure(48_000.0, 512).expect("configure");
            let (left, right) = stereo_block(&mut *module, &params, &note, 2048);
            let peak = peak_of(&left);
            assert!(
                peak > 0.05,
                "waveform {waveform} must be audible (peak {peak})"
            );
            assert!(
                peak < 1.5,
                "waveform {waveform} must stay bounded (peak {peak})"
            );
            assert!(left.iter().all(|sample| sample.is_finite()));
            assert!(right.iter().all(|sample| sample.is_finite()));
            if waveform > 0 {
                let diff = left
                    .iter()
                    .zip(rendered[0].iter())
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0f32, f32::max);
                assert!(
                    diff > 1e-3,
                    "waveform {waveform} must differ from sine (diff {diff})"
                );
            }
            rendered.push(left);
        }
        for i in 0..rendered.len() {
            for j in (i + 1)..rendered.len() {
                let diff = rendered[i]
                    .iter()
                    .zip(rendered[j].iter())
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0f32, f32::max);
                assert!(
                    diff > 1e-4,
                    "waveforms {i} and {j} must differ (diff {diff})"
                );
            }
        }
        // A non-sine modulator waveform changes the FM sidebands of a sine carrier.
        let mut base = state.params.clone();
        base[FM_PARAM_FEEDBACK as usize - 1] = 0.0;
        base[FM_PARAM_VELOCITY as usize - 1] = 0.0;
        base[fm_operator_parameter_id(0, FM_OP_LEVEL) as usize - 1] = 1.0;
        base[fm_operator_parameter_id(1, FM_OP_LEVEL) as usize - 1] = 0.5;
        base[fm_operator_parameter_id(2, FM_OP_LEVEL) as usize - 1] = 0.0;
        base[fm_operator_parameter_id(3, FM_OP_LEVEL) as usize - 1] = 0.0;
        let render_with_mod_wave = |waveform: usize| -> Vec<f32> {
            let mut params = base.clone();
            params[fm_operator_waveform_id(1) as usize - 1] =
                waveform as f32 / (FM_WAVEFORM_COUNT - 1) as f32;
            let control = Arc::new(ModuleControl::new(&state));
            let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
            module.configure(48_000.0, 512).expect("configure");
            stereo_block(&mut *module, &params, &note, 2048).0
        };
        let sine_mod = render_with_mod_wave(0);
        let square_mod = render_with_mod_wave(3);
        let mod_diff = sine_mod
            .iter()
            .zip(square_mod.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            mod_diff > 1e-2,
            "modulator waveform must change the FM output (diff {mod_diff})"
        );
    }

    #[test]
    fn fm_synth_wavetable_mode_uses_operator_table_and_wt_position() {
        let table_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("wavetables")
            .join("Basic")
            .join("Sine To Sawtooth HQ.wav");
        let mut state = ModuleState::default_for(ModuleKind::FmSynth);
        state.fm_wavetables[0] = table_path.to_string_lossy().into_owned();
        let note = [vec![fm_note_on(0, 69, 1.0)]];
        let render = |mode: f32, position: f32| -> (Vec<f32>, Arc<ModuleControl>) {
            let control = Arc::new(ModuleControl::new(&state));
            let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
            module.configure(48_000.0, 512).expect("configure");
            let mut params = state.params.clone();
            params[FM_PARAM_FEEDBACK as usize - 1] = 0.0;
            params[FM_PARAM_VELOCITY as usize - 1] = 0.0;
            params[fm_operator_parameter_id(0, FM_OP_LEVEL) as usize - 1] = 1.0;
            for op in 1..FM_OPERATOR_COUNT {
                params[fm_operator_parameter_id(op, FM_OP_LEVEL) as usize - 1] = 0.0;
            }
            params[fm_operator_mode_id(0) as usize - 1] = mode;
            params[fm_operator_wt_pos_id(0) as usize - 1] = position;
            let (left, _) = stereo_block(&mut *module, &params, &note, 4096);
            (left, control)
        };
        let (analog, _) = render(0.0, 0.0);
        let (wt_start, control) = render(1.0, 0.0);
        assert!(
            control.loaded_fm_wavetable(0).is_some(),
            "wavetable mode must publish the loaded operator table"
        );
        let (wt_end, _) = render(1.0, 1.0);
        assert!(analog.iter().all(|sample| sample.is_finite()));
        assert!(wt_start.iter().all(|sample| sample.is_finite()));
        assert!(peak_of(&wt_start) > 0.1, "wavetable mode must be audible");
        assert!(peak_of(&wt_end) > 0.1, "wavetable end frame must be audible");
        let position_diff = wt_start
            .iter()
            .zip(wt_end.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            position_diff > 1e-2,
            "WT Pos must select a different frame (diff {position_diff})"
        );
        let analog_diff = analog
            .iter()
            .zip(wt_end.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            analog_diff > 1e-2,
            "wavetable mode must replace the Analog waveform (diff {analog_diff})"
        );
    }

    #[test]
    fn fm_synth_custom_routing_operator_disable_and_global_amp_envelope() {
        let state = ModuleState::default_for(ModuleKind::FmSynth);
        let note = [vec![fm_note_on(0, 69, 1.0)]];
        let render = |params: &[f32]| -> Vec<f32> {
            let control = Arc::new(ModuleControl::new(&state));
            let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
            module.configure(48_000.0, 512).expect("configure");
            stereo_block(&mut *module, params, &note, 4096).0
        };
        // Custom algorithm defaults to the 4 -> 3 -> 2 -> 1 chain with OP1 as carrier.
        let mut custom = state.params.clone();
        custom[FM_PARAM_ALGORITHM as usize - 1] =
            FM_CUSTOM_ALGORITHM_INDEX as f32 / (FM_ALGORITHM_COUNT - 1) as f32;
        custom[FM_PARAM_FEEDBACK as usize - 1] = 0.0;
        custom[FM_PARAM_VELOCITY as usize - 1] = 0.0;
        let chain = render(&custom);
        assert!(peak_of(&chain) > 0.1, "custom chain must sound");
        // Disabling the carrier OP1 silences the output.
        let mut disabled = custom.clone();
        disabled[fm_operator_enable_id(0) as usize - 1] = 0.0;
        let silent = render(&disabled);
        assert!(
            peak_of(&silent) < 1e-5,
            "disabled carrier must be silent: {}",
            peak_of(&silent)
        );
        // Disabling a modulator (OP2) changes the timbre.
        let mut mod_off = custom.clone();
        mod_off[fm_operator_enable_id(1) as usize - 1] = 0.0;
        let mod_off_left = render(&mod_off);
        let diff = chain
            .iter()
            .zip(mod_off_left.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            diff > 1e-2,
            "disabling a modulator must change the sound (diff {diff})"
        );
        // Direct custom edge OP2 -> OP1 (other edges cleared).
        let mut direct = custom.clone();
        direct[fm_operator_edges_id(0) as usize - 1] = 0.0;
        direct[fm_operator_edges_id(1) as usize - 1] = 1.0 / 15.0;
        direct[fm_operator_edges_id(2) as usize - 1] = 0.0;
        direct[fm_operator_edges_id(3) as usize - 1] = 0.0;
        direct[fm_operator_parameter_id(1, FM_OP_LEVEL) as usize - 1] = 0.8;
        let direct_left = render(&direct);
        assert!(peak_of(&direct_left) > 0.1);
        assert_ne!(
            direct_left, chain,
            "custom edge routing must change the output"
        );
        // Custom output toggle: OP2 added as a second carrier.
        let mut two_carriers = direct.clone();
        two_carriers[fm_operator_out_id(1) as usize - 1] = 1.0;
        let two_left = render(&two_carriers);
        assert_ne!(
            two_left, direct_left,
            "adding a custom carrier must change the output"
        );
        assert_eq!(fm_custom_order([0b0010, 0b0001, 0, 0]), None);

        // Global amplitude envelope: slow attack starts quiet and ramps up.
        let mut slow = state.params.clone();
        slow[FM_PARAM_VELOCITY as usize - 1] = 0.0;
        slow[FM_PARAM_AMP_ATTACK as usize - 1] =
            FM_SYNTH_PARAMS[FM_PARAM_AMP_ATTACK as usize - 1].plain_to_normalized(0.5);
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        module.configure(48_000.0, 512).expect("configure");
        let (early, _) = stereo_block(&mut *module, &slow, &note, 2400);
        let (late, _) = stereo_block(&mut *module, &slow, &[Vec::new()], 24_000);
        assert!(
            peak_of(&early) < 0.15,
            "global amp attack should start quiet: {}",
            peak_of(&early)
        );
        assert!(
            peak_of(&late) > 0.2,
            "global amp attack should reach full level: {}",
            peak_of(&late)
        );
        // Global sustain 0 with a short decay fades a held note.
        let mut decay = state.params.clone();
        decay[FM_PARAM_VELOCITY as usize - 1] = 0.0;
        decay[FM_PARAM_AMP_SUSTAIN as usize - 1] = 0.0;
        decay[FM_PARAM_AMP_DECAY as usize - 1] =
            FM_SYNTH_PARAMS[FM_PARAM_AMP_DECAY as usize - 1].plain_to_normalized(0.05);
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        module.configure(48_000.0, 512).expect("configure");
        let _ = stereo_block(&mut *module, &decay, &note, 480);
        let (tail, _) = stereo_block(&mut *module, &decay, &[Vec::new()], 12_000);
        let tail_tail = &tail[tail.len() - 1024..];
        assert!(
            peak_of(tail_tail) < 1e-3,
            "global amp decay to 0 should fade the note: {}",
            peak_of(tail_tail)
        );
        // Gain param lowers the output level.
        let mut quiet = state.params.clone();
        quiet[FM_PARAM_VELOCITY as usize - 1] = 0.0;
        quiet[FM_PARAM_GAIN as usize - 1] =
            FM_SYNTH_PARAMS[FM_PARAM_GAIN as usize - 1].plain_to_normalized(-60.0);
        let quiet_left = render(&quiet);
        assert!(
            peak_of(&quiet_left) < peak_of(&chain) * 0.01,
            "gain must scale the output"
        );
    }

    #[test]
    fn fm_synth_feedback_and_operator_envelopes_shape_the_sound() {
        let state = ModuleState::default_for(ModuleKind::FmSynth);
        let note = [vec![fm_note_on(0, 69, 1.0)]];
        // Algorithm 3: 4 -> 3 and 2 -> 1; OP3 and OP1 are carriers. Feedback on OP4 changes
        // the waveform of carrier OP3 while staying bounded.
        let mut params = state.params.clone();
        params[FM_PARAM_VELOCITY as usize - 1] = 0.0;
        params[FM_PARAM_ALGORITHM as usize - 1] = 2.0 / 7.0;
        params[fm_operator_parameter_id(2, FM_OP_LEVEL) as usize - 1] = 1.0;
        params[fm_operator_parameter_id(3, FM_OP_LEVEL) as usize - 1] = 0.7;
        params[FM_PARAM_FEEDBACK as usize - 1] = 0.0;
        let control = Arc::new(ModuleControl::new(&state));
        let mut dry = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        dry.configure(48_000.0, 512).expect("configure");
        let (dry_left, _) = stereo_block(&mut *dry, &params, &note, 4096);
        params[FM_PARAM_FEEDBACK as usize - 1] = 0.8;
        let control = Arc::new(ModuleControl::new(&state));
        let mut wet = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        wet.configure(48_000.0, 512).expect("configure");
        let (wet_left, _) = stereo_block(&mut *wet, &params, &note, 4096);
        assert_ne!(dry_left, wet_left, "feedback must change the operator waveform");
        assert!(
            peak_of(&wet_left) < 4.0 && wet_left.iter().all(|sample| sample.is_finite()),
            "feedback must stay finite and bounded"
        );

        // Slow attack: every operator starts quiet and ramps up over 500 ms.
        let mut params = state.params.clone();
        params[FM_PARAM_VELOCITY as usize - 1] = 0.0;
        let slow_attack = FM_SYNTH_PARAMS[fm_operator_parameter_id(0, FM_OP_ATTACK) as usize - 1]
            .plain_to_normalized(0.5);
        for op in 0..FM_OPERATOR_COUNT {
            params[fm_operator_parameter_id(op, FM_OP_ATTACK) as usize - 1] = slow_attack;
        }
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
        module.configure(48_000.0, 512).expect("configure");
        let (early, _) = stereo_block(&mut *module, &params, &note, 2400);
        let (late, _) = stereo_block(&mut *module, &params, &[Vec::new()], 24_000);
        assert!(
            peak_of(&early) < 0.15,
            "slow attack should start quiet: {}",
            peak_of(&early)
        );
        assert!(
            peak_of(&late) > 0.2,
            "slow attack should reach full level: {}",
            peak_of(&late)
        );

        // Short release silences the voice quickly; long release keeps it audible.
        let render_after_release = |release_seconds: f64| -> f32 {
            let mut params = state.params.clone();
            params[FM_PARAM_VELOCITY as usize - 1] = 0.0;
            params[fm_operator_parameter_id(0, FM_OP_RELEASE) as usize - 1] =
                FM_SYNTH_PARAMS[fm_operator_parameter_id(0, FM_OP_RELEASE) as usize - 1]
                    .plain_to_normalized(release_seconds);
            params[FM_PARAM_AMP_RELEASE as usize - 1] =
                FM_SYNTH_PARAMS[FM_PARAM_AMP_RELEASE as usize - 1]
                    .plain_to_normalized(release_seconds);
            let control = Arc::new(ModuleControl::new(&state));
            let mut module = create_builtin_module(ModuleKind::FmSynth, Arc::clone(&control));
            module.configure(48_000.0, 512).expect("configure");
            let _ = stereo_block(&mut *module, &params, &note, 2400);
            let (released, _) = stereo_block(
                &mut *module,
                &params,
                &[vec![fm_note_off(0, 69)]],
                4800,
            );
            // Measure the tail of the block (100 ms after note-off), not its first sample.
            let tail = &released[released.len().saturating_sub(1024)..];
            peak_of(tail)
        };
        let short = render_after_release(0.01);
        let long = render_after_release(1.0);
        assert!(short < 1e-3, "short release should be silent: {short}");
        assert!(long > 0.1, "long release should still sound: {long}");
    }

    #[test]
    fn oscillator_renders_monophonic_waveforms_with_pitch_bend_and_glide() {
        let state = ModuleState::default_for(ModuleKind::Oscillator);
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::Oscillator, Arc::clone(&control));
        module.configure(48_000.0, 512).expect("configure");
        let mut params = state.params.clone();
        params[6] = 1.0; // full level
        let note = |key: u8| {
            vec![vec![MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key,
                velocity: 1.0,
                note_id: None,
            }]]
        };
        // Mono: two simultaneous notes produce the last held pitch only.
        let mut left_all = Vec::new();
        for _ in 0..8 {
            let (left, right) = stereo_block(&mut *module, &params, &note(69), 512);
            assert_eq!(left.len(), 512);
            assert_eq!(peak_of(&right), peak_of(&right));
            left_all.extend_from_slice(&left);
        }
        assert!(peak_of(&left_all) > 0.1, "oscillator must produce audio");
        assert!(zero_crossings(&left_all) > 50);
        assert!(
            (control.display_rate() - 440.0).abs() < 5.0,
            "oscillator must report its frequency for the UI animation: {}",
            control.display_rate()
        );
        // Four waveforms are all non-silent and differ from each other.
        let mut waveforms = Vec::new();
        for waveform in 0..4usize {
            params[0] = waveform as f32 / 3.0;
            let control = Arc::new(ModuleControl::new(&state));
            let mut osc = create_builtin_module(ModuleKind::Oscillator, control);
            osc.configure(48_000.0, 512).expect("configure");
            let (left, _) = stereo_block(&mut *osc, &params, &note(69), 512);
            assert!(peak_of(&left) > 0.1, "waveform {waveform} must sound");
            waveforms.push(left);
        }
        assert_ne!(waveforms[0], waveforms[1]);
        assert_ne!(waveforms[2], waveforms[3]);

        // Pitch: A4 (440 Hz) vs A5 (880 Hz) doubles the zero-crossing rate.
        params[0] = 0.0;
        let render_key = |key: u8| -> Vec<f32> {
            let control = Arc::new(ModuleControl::new(&state));
            let mut osc = create_builtin_module(ModuleKind::Oscillator, control);
            osc.configure(48_000.0, 512).expect("configure");
            let (left, _) = stereo_block(&mut *osc, &params, &note(key), 2048);
            left
        };
        let a4 = zero_crossings(&render_key(69));
        let a5 = zero_crossings(&render_key(81));
        let ratio = a5 as f32 / a4.max(1) as f32;
        assert!((ratio - 2.0).abs() < 0.2, "A5/A4 zero crossings ratio {ratio}");

        // Pitch bend: full bend with range 12 semitones shifts up one octave.
        let control = Arc::new(ModuleControl::new(&state));
        let mut osc = create_builtin_module(ModuleKind::Oscillator, control);
        osc.configure(48_000.0, 512).expect("configure");
        params[3] = 12.0 / 24.0; // bend range = 12 semitones
        let bend_events = vec![vec![
            MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key: 69,
                velocity: 1.0,
                note_id: None,
            },
            MidiEvent::PitchBend {
                offset: 0,
                channel: 0,
                value: 16_383,
            },
        ]];
        let (bent, _) = stereo_block(&mut *osc, &params, &bend_events, 2048);
        let bend_ratio = zero_crossings(&bent) as f32 / a4.max(1) as f32;
        assert!((bend_ratio - 2.0).abs() < 0.25, "bent ratio {bend_ratio}");

        // Glide: a legato note change with glide takes time before reaching the new pitch.
        let glide_params = {
            let mut p = params.clone();
            p[3] = 0.0;
            p[2] = 0.1; // 0.2 s glide
            p
        };
        let control = Arc::new(ModuleControl::new(&state));
        let mut osc = create_builtin_module(ModuleKind::Oscillator, control);
        osc.configure(48_000.0, 512).expect("configure");
        let _ = stereo_block(&mut *osc, &glide_params, &note(69), 512);
        let (glided, _) = stereo_block(&mut *osc, &glide_params, &note(81), 480);
        // In the first 10 ms after the note change the pitch is still close to 440 Hz (~4 cycles)
        // instead of 880 Hz (~9 cycles).
        let crossings = zero_crossings(&glided);
        assert!(
            crossings <= 13,
            "glide should delay the pitch rise, got {crossings} crossings"
        );

        // Audio-rate FM/PM input: depth 0 ignores the modulator, depth > 0 changes the output.
        let make_modulator = |phase_offset: f32| -> Vec<f32> {
            (0..512)
                .map(|index| {
                    (std::f32::consts::TAU * (220.0 * index as f32 / 48_000.0 + phase_offset)).sin()
                })
                .collect()
        };
        let render_with_input = |mode_fm: bool, depth: f32| -> Vec<f32> {
            let mut p = params.clone();
            p[5] = f32::from(mode_fm);
            p[4] = depth;
            let control = Arc::new(ModuleControl::new(&state));
            let mut osc = create_builtin_module(ModuleKind::Oscillator, control);
            osc.configure(48_000.0, 512).expect("configure");
            let modulator = make_modulator(0.0);
            let modulator_channels = [modulator.as_slice(), modulator.as_slice()];
            let inputs = [AudioInputBus {
                channels: &modulator_channels,
            }];
            let mut left = vec![0.0f32; 512];
            let mut right = vec![0.0f32; 512];
            let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
            let mut outputs = [AudioOutputBus {
                channels: &mut channels,
            }];
            let midi = note(69);
            let mut midi_out: [Vec<MidiEvent>; 0] = [];
            let mut context = ModuleProcessContext {
                transport: TransportState::default(),
                sample_rate: 48_000.0,
                num_samples: 512,
                parameters: &p,
                inputs: &inputs,
                outputs: &mut outputs,
                midi_in: &midi,
                midi_out: &mut midi_out,
            };
            assert!(osc.process(&mut context));
            left
        };
        let dry = render_with_input(false, 0.0);
        let pm = render_with_input(false, 1.0);
        let fm = render_with_input(true, 1.0);
        assert!(peak_of(&dry) > 0.1);
        assert_ne!(dry, pm, "PM modulation must alter the oscillator output");
        assert_ne!(dry, fm, "FM modulation must alter the oscillator output");
        assert_ne!(pm, fm, "PM and FM modes must differ");
    }

    #[test]
    fn sampler_plays_one_shot_loops_pitch_varispeed_timestretch_and_records() {
        let path = write_test_sample("sampler", 4_800); // 0.1 s at 48 kHz
        let mut state = ModuleState::default_for(ModuleKind::Sampler);
        state.sample = path.to_string_lossy().into_owned();
        let note_on = |key: u8| {
            vec![vec![MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key,
                velocity: 1.0,
                note_id: None,
            }]]
        };
        let make_module = |state: &ModuleState| -> (Arc<ModuleControl>, Box<dyn BuiltinModule>) {
            let control = Arc::new(ModuleControl::new(state));
            let mut module = create_builtin_module(ModuleKind::Sampler, Arc::clone(&control));
            module.configure(48_000.0, 256).expect("configure");
            (control, module)
        };

        // One-shot: sound starts at the MIDI note and stops at the end of the sample.
        let (control, mut sampler) = make_module(&state);
        let preview = control.loaded_sample().expect("sample preview");
        assert_eq!(preview.frames(), 4_800);
        let params = state.params.clone();
        let (first, _) = stereo_block(&mut *sampler, &params, &note_on(60), 256);
        assert!(peak_of(&first) > 0.1, "sampler one-shot must sound");
        let mut last = vec![0.0f32; 256];
        for _ in 0..29 {
            let (left, _) = stereo_block(&mut *sampler, &params, &[], 256);
            last = left;
        }
        assert!(peak_of(&last) < 1e-4, "one-shot must stop after the sample end");

        // Loop: keeps playing after the sample duration.
        let mut loop_state = state.clone();
        loop_state.params[0] = 0.5; // Loop
        let (_, mut looper) = make_module(&loop_state);
        let mut loop_peak = 0.0f32;
        for _ in 0..30 {
            let (left, _) = stereo_block(&mut *looper, &loop_state.params, &note_on(60), 256);
            loop_peak = loop_peak.max(peak_of(&left));
        }
        assert!(loop_peak > 0.05, "looping sampler must keep sounding");

        // Reverse loop and ping-pong loops also produce audio.
        for direction in [1usize, 2usize] {
            let mut dir_state = state.clone();
            dir_state.params[0] = 0.5;
            dir_state.params[1] = direction as f32 / 2.0;
            let (_, mut module) = make_module(&dir_state);
            let mut peak = 0.0f32;
            for _ in 0..20 {
                let (left, _) = stereo_block(&mut *module, &dir_state.params, &note_on(60), 256);
                peak = peak.max(peak_of(&left));
            }
            assert!(peak > 0.05, "loop direction {direction} must sound");
        }

        // Monophonic free-running mode starts without any MIDI note.
        let mut free_state = state.clone();
        free_state.params[0] = 0.5;
        free_state.params[2] = 1.0; // Monophonic
        let (_, mut free_sampler) = make_module(&free_state);
        let mut free_peak = 0.0f32;
        for _ in 0..10 {
            let (left, _) = stereo_block(&mut *free_sampler, &free_state.params, &[], 256);
            free_peak = free_peak.max(peak_of(&left));
        }
        assert!(free_peak > 0.05, "monophonic free sampler must play without MIDI");

        // Pitch +12 semitones halves the one-shot duration.
        let mut high_state = state.clone();
        high_state.params[3] = 0.5 + 12.0 / 48.0;
        let (_, mut high) = make_module(&high_state);
        let mut last = vec![0.0f32; 256];
        for block in 0..13 {
            let midi = if block == 0 { note_on(60) } else { Vec::new() };
            let (left, _) = stereo_block(&mut *high, &high_state.params, &midi, 256);
            last = left;
        }
        assert!(peak_of(&last) < 1e-4, "pitch +12 must finish the one-shot twice as fast");

        // Varispeed and finetune are independent: varispeed 1.0 (normalized 0.5) + 100 cents
        // shortens the sample; check audio remains valid.
        let mut fine_state = state.clone();
        fine_state.params[4] = 1.0; // +100 cents
        let (_, mut fine) = make_module(&fine_state);
        let (left, _) = stereo_block(&mut *fine, &fine_state.params, &note_on(60), 256);
        assert!(left.iter().all(|value| value.is_finite()) && peak_of(&left) > 0.05);

        // Signalsmith Stretch: pitch shifts without changing the sample rate, and a 4x stretch
        // keeps a one-shot sounding well past the original 0.1 s duration.
        let mut stretch_state = state.clone();
        stretch_state.params[6] = 1.0; // timestretch on
        stretch_state.params[7] = 1.0; // time stretch = 4x
        let (_, mut stretched) = make_module(&stretch_state);
        let mut stretched_peak = 0.0f32;
        let mut late_peak = 0.0f32;
        for block in 0..30 {
            let midi = if block == 0 { note_on(60) } else { Vec::new() };
            let (left, _) = stereo_block(&mut *stretched, &stretch_state.params, &midi, 256);
            stretched_peak = stretched_peak.max(peak_of(&left));
            if block >= 22 {
                late_peak = late_peak.max(peak_of(&left));
            }
        }
        assert!(stretched_peak > 0.02, "timestretched sampler must sound");
        assert!(
            late_peak > 0.001,
            "4x timestretch should still play after 0.1 s (peak {late_peak})"
        );
        // Pitch shift through Stretch (no time change): still produces audio.
        let mut shifted_state = state.clone();
        shifted_state.params[0] = 0.5; // Loop so the Stretch engine can ramp up
        shifted_state.params[6] = 1.0;
        shifted_state.params[3] = 0.75; // +12 semitones
        let (_, mut shifted) = make_module(&shifted_state);
        let mut shifted_peak = 0.0f32;
        for block in 0..48 {
            let midi = if block == 0 { note_on(60) } else { Vec::new() };
            let (left, _) = stereo_block(&mut *shifted, &shifted_state.params, &midi, 256);
            shifted_peak = shifted_peak.max(peak_of(&left));
        }
        assert!(
            shifted_peak > 0.05,
            "pitch-shifted sampler must sound (peak {shifted_peak})"
        );

        // Recording: incoming audio is captured into the lock-free recorder.
        let (record_control, mut recorder_sampler) = make_module(&state);
        assert!(record_control.start_recording());
        assert!(record_control.is_recording());
        let input: Vec<f32> = (0..256)
            .map(|index| (std::f32::consts::TAU * 330.0 * index as f32 / 48_000.0).sin() * 0.5)
            .collect();
        let input_channels = [input.as_slice(), input.as_slice()];
        let inputs = [AudioInputBus {
            channels: &input_channels,
        }];
        let mut left = vec![0.0f32; 256];
        let mut right = vec![0.0f32; 256];
        let mut channels = [left.as_mut_slice(), right.as_mut_slice()];
        let mut outputs = [AudioOutputBus {
            channels: &mut channels,
        }];
        let midi: [Vec<MidiEvent>; 1] = [Vec::new()];
        let mut midi_out: [Vec<MidiEvent>; 0] = [];
        let mut context = ModuleProcessContext {
            transport: TransportState::default(),
            sample_rate: 48_000.0,
            num_samples: 256,
            parameters: &params,
            inputs: &inputs,
            outputs: &mut outputs,
            midi_in: &midi,
            midi_out: &mut midi_out,
        };
        assert!(recorder_sampler.process(&mut context));
        let take = record_control
            .stop_recording("take.wav")
            .expect("recorded snapshot");
        assert_eq!(take.frames(), 256);
        assert!(peak_of(take.left()) > 0.4);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sampler_regions_loop_zone_multiple_samples_and_mono_glide() {
        let dir = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("sampler-features-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        let write_constant = |name: &str, frames: usize, value: f32| -> std::path::PathBuf {
            let left = vec![value; frames];
            let right = left.clone();
            let sample = SampleBuffer::from_stereo(left, right, 48_000.0, name);
            let path = dir.join(name);
            sample::write_wav_file(&path, &sample).expect("write test sample");
            path
        };
        let sample_a = write_constant("a.wav", 4_800, 0.5);
        let sample_b = write_constant("b.wav", 4_800, -0.5);
        let sample_a_key = sample_a.to_string_lossy().into_owned();
        let sample_b_key = sample_b.to_string_lossy().into_owned();
        let note_on = |key: u8| {
            vec![vec![MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key,
                velocity: 1.0,
                note_id: None,
            }]]
        };
        let note_off = |key: u8| {
            vec![vec![MidiEvent::NoteOff {
                offset: 0,
                channel: 0,
                key,
                velocity: 0.0,
                note_id: None,
            }]]
        };
        let make_sampler = |state: &ModuleState| -> (Arc<ModuleControl>, SamplerModule) {
            let control = Arc::new(ModuleControl::new(state));
            let mut module = SamplerModule::new(Arc::clone(&control));
            module.configure(48_000.0, 256).expect("configure");
            (control, module)
        };

        // Playback start/end: region 25%..50% of a 4800-frame sample lasts ~1200 frames.
        let mut state = ModuleState::default_for(ModuleKind::Sampler);
        state.sample = sample_a_key.clone();
        let (_, mut sampler) = make_sampler(&state);
        let mut params = state.params.clone();
        params[11] = 0.25; // Start = 25%
        params[12] = 0.50; // End = 50%
        let (first, _) = stereo_block(&mut sampler, &params, &note_on(60), 256);
        assert!(peak_of(&first) > 0.1, "start/end region must sound");
        let active = sampler
            .voices
            .iter()
            .find(|voice| voice.active)
            .expect("active sampler voice");
        assert!(
            (active.position - 1_456.0).abs() < 2.0,
            "voice must start at 25% of 4800 frames: {}",
            active.position
        );
        let mut last = vec![0.0f32; 256];
        for _ in 0..8 {
            let (left, _) = stereo_block(&mut sampler, &params, &[], 256);
            last = left;
        }
        assert!(
            peak_of(&last) < 1e-5,
            "one-shot must stop at the playback end"
        );

        // Loop zone: a sample with +0.5 in the first quarter and -0.5 in the last quarter;
        // looping inside the last quarter must keep playing the negative region forever.
        let mut loop_sample_left = vec![0.0f32; 4_800];
        for (index, slot) in loop_sample_left.iter_mut().enumerate() {
            if index < 1_200 {
                *slot = 0.5;
            } else if index >= 3_600 {
                *slot = -0.5;
            }
        }
        let loop_sample = SampleBuffer::from_stereo(
            loop_sample_left.clone(),
            loop_sample_left,
            48_000.0,
            "loop-zone.wav",
        );
        let loop_path = dir.join("loop-zone.wav");
        sample::write_wav_file(&loop_path, &loop_sample).expect("write loop sample");
        let mut loop_state = ModuleState::default_for(ModuleKind::Sampler);
        loop_state.sample = loop_path.to_string_lossy().into_owned();
        let (_, mut looper) = make_sampler(&loop_state);
        let mut loop_params = loop_state.params.clone();
        loop_params[0] = 0.5; // Loop
        loop_params[13] = 0.75; // Loop start 75%
        loop_params[14] = 1.0; // Loop end 100%
        let (first_loop, _) = stereo_block(&mut looper, &loop_params, &note_on(60), 256);
        assert!(
            first_loop.iter().any(|value| *value > 0.1),
            "loop playback starts at the playback start"
        );
        let mut late_loop = vec![0.0f32; 256];
        for _ in 0..24 {
            let (left, _) = stereo_block(&mut looper, &loop_params, &[], 256);
            late_loop = left;
        }
        assert!(
            late_loop.iter().any(|value| *value < -0.1) && peak_of(&late_loop) > 0.1,
            "loop zone must keep playing inside 75%..100%"
        );

        // Multiple samples: round robin cycles through loaded slots, random picks loaded slots,
        // single mode uses the selected slot.
        let mut multi_state = ModuleState::default_for(ModuleKind::Sampler);
        multi_state.samples[0] = sample_a_key.clone();
        multi_state.samples[1] = sample_b_key.clone();
        multi_state.sample = sample_a_key.clone();

        let (_, mut round_robin) = make_sampler(&multi_state);
        let mut rr_params = multi_state.params.clone();
        rr_params[0] = 0.5; // Loop so voices stay alive between checks
        rr_params[17] = 0.5; // sample_mode = Round robin (index 1)
        let mut seen = Vec::new();
        for key in [60u8, 62, 64, 65] {
            let _ = stereo_block(&mut round_robin, &rr_params, &note_on(key), 64);
            let voice = round_robin
                .voices
                .iter()
                .filter(|voice| voice.active)
                .max_by_key(|voice| voice.age)
                .expect("active voice");
            seen.push(voice.sample_index);
            round_robin.panic();
        }
        assert_eq!(seen, vec![0, 1, 0, 1], "round robin must cycle slots");

        let (_, mut random) = make_sampler(&multi_state);
        let mut random_params = rr_params.clone();
        random_params[17] = 1.0; // sample_mode = Random (index 2)
        let mut random_seen = std::collections::HashSet::new();
        for key in 0..24u8 {
            let _ = stereo_block(&mut random, &random_params, &note_on(60 + key), 64);
            let voice = random
                .voices
                .iter()
                .filter(|voice| voice.active)
                .max_by_key(|voice| voice.age)
                .expect("active voice");
            random_seen.insert(voice.sample_index);
            random.panic();
        }
        assert_eq!(
            random_seen,
            [0usize, 1usize].into_iter().collect(),
            "random mode must pick among loaded slots"
        );

        let (_, mut single) = make_sampler(&multi_state);
        let mut single_params = multi_state.params.clone();
        single_params[18] = 1.0 / 7.0; // sample_slot = slot 2 (index 1)
        let _ = stereo_block(&mut single, &single_params, &note_on(60), 64);
        let voice = single
            .voices
            .iter()
            .find(|voice| voice.active)
            .expect("active voice");
        assert_eq!(voice.sample_index, 1, "single mode uses the selected slot");

        // Monophonic glide (Glide On): overlapping notes glide gradually from old to new key.
        let mut glide_state = ModuleState::default_for(ModuleKind::Sampler);
        glide_state.sample = sample_a_key.clone();
        glide_state.params[0] = 0.5; // Loop
        glide_state.params[2] = 1.0; // Monophonic
        glide_state.params[15] = 1.0; // Glide mode = Glide On
        glide_state.params[16] = 0.25; // Glide time = 0.5 s
        let (_, mut glide) = make_sampler(&glide_state);
        let _ = stereo_block(&mut glide, &glide_state.params, &note_on(60), 256);
        let _ = stereo_block(&mut glide, &glide_state.params, &note_on(72), 256);
        let voice = glide
            .voices
            .iter()
            .find(|voice| voice.active)
            .expect("glide voice");
        assert!(
            voice.current_key > 60.01 && voice.current_key < 66.0,
            "glide should be in progress: {}",
            voice.current_key
        );
        assert_eq!(voice.target_key, 72.0);
        for _ in 0..450 {
            let _ = stereo_block(&mut glide, &glide_state.params, &[], 256);
        }
        let voice = glide
            .voices
            .iter()
            .find(|voice| voice.active)
            .expect("glide voice");
        assert!(
            (voice.current_key - 72.0).abs() < 0.25,
            "glide should reach the target: {}",
            voice.current_key
        );

        // Glide On glides only while a previous note is still held; detached notes retrigger.
        let overlap_state = glide_state.clone();
        let (_, mut overlap) = make_sampler(&overlap_state);
        let _ = stereo_block(&mut overlap, &overlap_state.params, &note_on(60), 256);
        let _ = stereo_block(&mut overlap, &overlap_state.params, &note_on(72), 256);
        let voice = overlap
            .voices
            .iter()
            .find(|voice| voice.active)
            .expect("overlap voice");
        assert!(
            voice.current_key > 60.01 && voice.current_key < 66.0,
            "overlapping note should glide: {}",
            voice.current_key
        );
        let (_, mut detached) = make_sampler(&overlap_state);
        let _ = stereo_block(&mut detached, &overlap_state.params, &note_on(60), 256);
        let _ = stereo_block(&mut detached, &overlap_state.params, &note_off(60), 256);
        let _ = stereo_block(&mut detached, &overlap_state.params, &note_on(72), 256);
        let voice = detached
            .voices
            .iter()
            .filter(|voice| voice.active)
            .max_by_key(|voice| voice.age)
            .expect("detached voice");
        assert_eq!(
            voice.current_key, 72.0,
            "detached notes must retrigger at the new pitch without glide"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sampler_defaults_match_reference_values() {
        let params = ModuleState::default_for(ModuleKind::Sampler).params;
        let display = |id: ParamId| {
            module_parameter_display(
                ModuleKind::Sampler,
                id,
                params[(id - 1) as usize],
            )
        };
        assert_eq!(display(4), "+0 semitones");
        assert_eq!(display(5), "+0 ct");
        assert_eq!(display(6), "1.00x");
        assert_eq!(display(11), "C4");
        assert_eq!(display(9), "80 %");
        assert_eq!(display(10), "C");
        assert_eq!(display(8), "1.00x");
        assert_eq!(display(12), "0 %");
        assert_eq!(display(13), "100 %");
        assert_eq!(display(14), "0 %");
        assert_eq!(display(15), "100 %");
        assert_eq!(display(17), "50 ms");
        assert_eq!(display(20), "5 ms");
        assert_eq!(display(21), "5 ms");
        assert_eq!(display(22), "100 ms");
        assert_eq!(display(23), "100 %");
        assert_eq!(display(24), "50 ms");
        assert_eq!(
            ModuleKind::Sampler.parameters()[0].display(params[0]),
            "One-shot"
        );
    }

    #[test]
    fn sampler_crossfade_adsr_and_loop_note_off() {
        let dir = std::env::temp_dir()
            .join("AllTogetherPluginTests")
            .join(format!("sampler-crossfade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        let write_sample = |name: &str, frames: usize, value: f32| -> std::path::PathBuf {
            let left = vec![value; frames];
            let right = left.clone();
            let sample = SampleBuffer::from_stereo(left, right, 48_000.0, name);
            let path = dir.join(name);
            sample::write_wav_file(&path, &sample).expect("write test sample");
            path
        };
        let constant_path = write_sample("constant.wav", 4_800, 0.5);
        let constant_key = constant_path.to_string_lossy().into_owned();
        let long_path = write_sample("long.wav", 48_000, 0.6);
        let long_key = long_path.to_string_lossy().into_owned();
        let note_on = |key: u8| {
            vec![vec![MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key,
                velocity: 1.0,
                note_id: None,
            }]]
        };
        let note_off = |key: u8| {
            vec![vec![MidiEvent::NoteOff {
                offset: 0,
                channel: 0,
                key,
                velocity: 0.0,
                note_id: None,
            }]]
        };
        let make_sampler = |state: &ModuleState| -> (Arc<ModuleControl>, SamplerModule) {
            let control = Arc::new(ModuleControl::new(state));
            let mut module = SamplerModule::new(Arc::clone(&control));
            module.configure(48_000.0, 256).expect("configure");
            (control, module)
        };

        // Crossfade: a 20 ms start fade removes the click at note-on and a 20 ms end fade
        // removes the click at the end of a one-shot; with Crossfade 0 the hard edges return.
        let mut state = ModuleState::default_for(ModuleKind::Sampler);
        state.sample = constant_key.clone();
        let (_, mut faded) = make_sampler(&state);
        let mut params = state.params.clone();
        params[19] = 0.02 / 0.2; // Crossfade 20 ms
        let (first, _) = stereo_block(&mut faded, &params, &note_on(60), 256);
        assert!(
            first[0].abs() < 1e-6,
            "start fade must begin at silence: {}",
            first[0]
        );
        assert!(
            peak_of(&first) > 0.02 && peak_of(&first) < 0.2,
            "start fade should still be ramping in the first block: {}",
            peak_of(&first)
        );
        let mut last_peak = 0.0f32;
        for _ in 0..18 {
            let (left, _) = stereo_block(&mut faded, &params, &[], 256);
            last_peak = peak_of(&left);
        }
        assert!(
            last_peak < 0.08,
            "end fade should ramp the one-shot down before the end: {last_peak}"
        );
        let (_, mut hard) = make_sampler(&state);
        let mut hard_params = state.params.clone();
        hard_params[19] = 0.0; // Crossfade off
        let (hard_first, _) = stereo_block(&mut hard, &hard_params, &note_on(60), 256);
        assert!(
            hard_first[0].abs() > 0.2,
            "without crossfade the sample starts at full level: {}",
            hard_first[0]
        );
        let mut hard_last = 0.0f32;
        for _ in 0..18 {
            let (left, _) = stereo_block(&mut hard, &hard_params, &[], 256);
            hard_last = peak_of(&left);
        }
        assert!(
            hard_last > 0.2,
            "without crossfade the one-shot ends without fade: {hard_last}"
        );

        // Loop crossfade: a sawtooth-like ramp has a continuous interior and a full-scale
        // discontinuity only at the loop boundary; the crossfade blends the wrap smoothly.
        let ramp_left: Vec<f32> = (0..4_800)
            .map(|index| -0.6 + 1.2 * (index as f32 / 4_800.0))
            .collect();
        let step_sample = SampleBuffer::from_stereo(
            ramp_left.clone(),
            ramp_left,
            48_000.0,
            "step-loop.wav",
        );
        let step_path = dir.join("step-loop.wav");
        sample::write_wav_file(&step_path, &step_sample).expect("write loop sample");
        let mut loop_state = ModuleState::default_for(ModuleKind::Sampler);
        loop_state.sample = step_path.to_string_lossy().into_owned();
        loop_state.params[0] = 0.5; // Loop
        let max_step = |crossfade: f32| -> f32 {
            let (_, mut looper) = make_sampler(&loop_state);
            let mut loop_params = loop_state.params.clone();
            loop_params[19] = crossfade / 0.2;
            let mut previous = 0.0f32;
            let mut max_delta = 0.0f32;
            for block in 0..25 {
                let midi = if block == 0 {
                    note_on(60)
                } else {
                    Vec::new()
                };
                let (left, _) = stereo_block(&mut looper, &loop_params, &midi, 256);
                for value in left {
                    max_delta = max_delta.max((value - previous).abs());
                    previous = value;
                }
            }
            max_delta
        };
        let hard_jump = max_step(0.0);
        let smooth_jump = max_step(0.02);
        assert!(
            hard_jump > 0.3,
            "a loop without crossfade should jump at the boundary: {hard_jump}"
        );
        assert!(
            smooth_jump < 0.05,
            "loop crossfade should remove the boundary jump: {smooth_jump}"
        );

        // Loop note-off: both polyphonic and monophonic loop voices stop after the key is
        // released instead of looping forever.
        for mono in [false, true] {
            let mut stop_state = ModuleState::default_for(ModuleKind::Sampler);
            stop_state.sample = constant_key.clone();
            stop_state.params[0] = 0.5; // Loop
            stop_state.params[2] = if mono { 1.0 } else { 0.0 };
            let (_, mut looper) = make_sampler(&stop_state);
            let (start, _) =
                stereo_block(&mut looper, &stop_state.params, &note_on(60), 256);
            assert!(peak_of(&start) > 0.1, "loop must sound (mono={mono})");
            let _ = stereo_block(&mut looper, &stop_state.params, &note_off(60), 256);
            let mut last = vec![0.0f32; 256];
            for _ in 0..20 {
                let (left, _) = stereo_block(&mut looper, &stop_state.params, &[], 256);
                last = left;
            }
            assert!(
                peak_of(&last) < 1e-5,
                "loop must stop on note-off (mono={mono}): {}",
                peak_of(&last)
            );
        }
        // One-shot still ignores note-off and plays to its end.
        let (_, mut one_shot) = make_sampler(&state);
        let _ = stereo_block(&mut one_shot, &state.params, &note_on(60), 256);
        let _ = stereo_block(&mut one_shot, &state.params, &note_off(60), 256);
        let (after_off, _) = stereo_block(&mut one_shot, &state.params, &[], 256);
        assert!(
            peak_of(&after_off) > 0.1,
            "one-shot must keep playing after note-off"
        );

        // ADSR play mode: Attack ramps up, Decay settles to Sustain, note-off triggers Release.
        let mut adsr_state = ModuleState::default_for(ModuleKind::Sampler);
        adsr_state.sample = long_key;
        adsr_state.params[0] = 1.0; // ADSR
        adsr_state.params[19] = 0.0; // Crossfade off to isolate the ADSR envelope
        adsr_state.params[20] = 0.05 / 5.0; // Attack 50 ms
        adsr_state.params[21] = 0.05 / 5.0; // Decay 50 ms
        adsr_state.params[22] = 0.5; // Sustain 50 %
        adsr_state.params[23] = 0.05 / 5.0; // Release 50 ms
        let (_, mut adsr) = make_sampler(&adsr_state);
        let (attack_block, _) =
            stereo_block(&mut adsr, &adsr_state.params, &note_on(60), 256);
        let attack_first = peak_of(&attack_block);
        let mut max_peak = attack_first;
        let mut sustain_peak = 0.0f32;
        for block in 1..40 {
            let (left, _) = stereo_block(&mut adsr, &adsr_state.params, &[], 256);
            let peak = peak_of(&left);
            max_peak = max_peak.max(peak);
            if block == 35 {
                sustain_peak = peak;
            }
        }
        assert!(
            attack_first < max_peak * 0.3,
            "ADSR attack should start low: {attack_first} vs {max_peak}"
        );
        assert!(
            sustain_peak > max_peak * 0.35 && sustain_peak < max_peak * 0.65,
            "ADSR sustain should sit at ~50 %: {sustain_peak} vs {max_peak}"
        );
        let (release_start, _) =
            stereo_block(&mut adsr, &adsr_state.params, &note_off(60), 256);
        assert!(
            peak_of(&release_start) > 0.02,
            "ADSR release should still be audible right after note-off"
        );
        let mut released = vec![0.0f32; 256];
        for _ in 0..15 {
            let (left, _) = stereo_block(&mut adsr, &adsr_state.params, &[], 256);
            released = left;
        }
        assert!(
            peak_of(&released) < 1e-5,
            "ADSR release must fade to silence: {}",
            peak_of(&released)
        );

        // Monophonic retrigger without glide: the old voice fades out while the new voice fades
        // in, so the note transition has no click (no abrupt cut to silence).
        let mut mono_state = ModuleState::default_for(ModuleKind::Sampler);
        mono_state.sample = constant_key.clone();
        mono_state.params[0] = 0.5; // Loop
        mono_state.params[2] = 1.0; // Monophonic
        mono_state.params[15] = 0.0; // Glide Off
        let (_, mut mono_transition) = make_sampler(&mono_state);
        let mut previous = 0.0f32;
        let mut max_delta = 0.0f32;
        for block in 0..8 {
            let midi = match block {
                0 => note_on(60),
                2 => note_on(67),
                _ => Vec::new(),
            };
            let (left, _) =
                stereo_block(&mut mono_transition, &mono_state.params, &midi, 256);
            for value in left {
                max_delta = max_delta.max((value - previous).abs());
                previous = value;
            }
        }
        assert!(
            max_delta < 0.05,
            "mono note transition must crossfade without a click: {max_delta}"
        );
        assert!(
            previous.abs() > 0.1,
            "the new mono note must keep sounding after the transition"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn granular_defaults_match_reference_values() {
        let state = ModuleState::default_for(ModuleKind::Granular);
        let expected = [
            (1, "90.00"),
            (2, "45.00"),
            (3, "30.00"),
            (4, "0.00"),
            (6, "0.00"),
            (7, "0.00"),
            (8, "15.00"),
            (10, "0.08"),
            (11, "65.00"),
            (12, "0.00"),
            (13, "85.00"),
            (14, "C3"),
            (15, "0.00"),
            (16, "100"),
            (17, "1/8"),
            (18, "70.00"),
            (19, "100.00"),
            (20, "15.00"),
            (21, "500"),
            (22, "75.00"),
            (23, "650"),
        ];
        for (id, display) in expected {
            assert_eq!(
                module_parameter_display(ModuleKind::Granular, id, state.params[id as usize - 1]),
                display,
                "granular parameter {id} default"
            );
        }
        assert_eq!(state.params[4], 0.0, "Phase align defaults Off");
        assert_eq!(state.params[8], 0.0, "Warm start defaults Off");
        assert_eq!(
            module_parameter_plain(ModuleKind::Granular, 14, state.params[13]),
            48.0,
            "Root note defaults to C3"
        );
        for (id, label) in [
            (7, "Reverse Random"),
            (8, "Position Random"),
            (10, "Pitch random"),
            (11, "Stereo Random"),
            (18, "Velocity"),
            (19, "Width"),
            (20, "Amp attack"),
            (21, "Amp decay"),
            (22, "Amp sustain"),
            (23, "Amp release"),
        ] {
            let descriptor =
                module_parameter_descriptor(ModuleKind::Granular, id).expect("granular param");
            assert_eq!(descriptor.short_title_en, label);
        }
    }

    #[test]
    fn granular_spawns_grains_scans_loops_and_randomizes() {
        // Tempo-synced grid rates (Free mode has no grid).
        assert_eq!(granular_sync_grid_hz(0, 120.0), None);
        assert!((granular_sync_grid_hz(1, 120.0).unwrap() - 0.5).abs() < 1e-4);
        assert!((granular_sync_grid_hz(3, 120.0).unwrap() - 2.0).abs() < 1e-4);
        assert!((granular_sync_grid_hz(4, 120.0).unwrap() - 4.0).abs() < 1e-4);
        assert!((granular_sync_grid_hz(6, 120.0).unwrap() - 16.0).abs() < 1e-4);

        let path = write_test_sample("granular", 48_000); // 1 s
        let mut state = ModuleState::default_for(ModuleKind::Granular);
        state.sample = path.to_string_lossy().into_owned();
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = create_builtin_module(ModuleKind::Granular, Arc::clone(&control));
        module.configure(48_000.0, 256).expect("configure");
        assert_eq!(control.loaded_sample().expect("preview").frames(), 48_000);
        let mut params = state.params.clone();
        params[0] = 0.35; // short grains (~20 ms)
        params[1] = 0.8; // dense free-rate cloud
        params[2] = 0.5; // centre position
        params[16] = 0.0; // Grain sync = Free
        let note_on = |key: u8, velocity: f32| {
            vec![vec![MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key,
                velocity,
                note_id: None,
            }]]
        };
        let note_off = |key: u8| {
            vec![vec![MidiEvent::NoteOff {
                offset: 0,
                channel: 0,
                key,
                velocity: 0.0,
                note_id: None,
            }]]
        };

        // A granular synth only sounds when a MIDI note is held.
        let (silent, _) = stereo_block(&mut *module, &params, &[], 256);
        assert!(peak_of(&silent) < 1e-6, "granular synth must be silent without MIDI");

        let mut peak = 0.0f32;
        for block in 0..12 {
            let midi = if block == 0 {
                note_on(60, 0.9)
            } else {
                Vec::new()
            };
            let (left, right) = stereo_block(&mut *module, &params, &midi, 256);
            assert!(left.iter().all(|value| value.is_finite()));
            assert!(right.iter().all(|value| value.is_finite()));
            peak = peak.max(peak_of(&left)).max(peak_of(&right));
        }
        assert!(peak > 0.01, "MIDI note must start the granular cloud");

        // Scan speed moves the displayed position; the loop region bounds the scan.
        let mut scanning = params.clone();
        scanning[3] = 1.0; // fastest positive scan (+4 x/s)
        let before_scan = control.phase();
        for _ in 0..4 {
            let _ = stereo_block(&mut *module, &scanning, &[], 256);
        }
        assert!(
            (control.phase() - before_scan).abs() > 0.001,
            "scan speed must advance the granular playhead"
        );
        let mut looped = scanning.clone();
        looped[14] = 0.25; // Loop start = 25 %
        looped[15] = 0.75; // Loop end = 75 %
        for _ in 0..24 {
            let _ = stereo_block(&mut *module, &looped, &[], 256);
            let phase = control.phase();
            assert!(
                (0.249..=0.751).contains(&phase),
                "granular playhead {phase} must stay inside the loop region"
            );
        }

        // Reverse chance, position/pitch/stereo scatter stay finite and audible.
        let mut random = params.clone();
        random[3] = 0.0; // no scan
        random[6] = 1.0; // 100 % reverse chance
        random[7] = 1.0; // 100 % position scatter
        random[9] = 1.0; // max pitch scatter
        random[10] = 1.0; // 100 % stereo scatter
        let mut random_peak = 0.0f32;
        for _ in 0..16 {
            let (left, right) = stereo_block(&mut *module, &random, &[], 256);
            assert!(left.iter().chain(right.iter()).all(|value| value.is_finite()));
            random_peak = random_peak.max(peak_of(&left)).max(peak_of(&right));
        }
        assert!(random_peak > 0.01, "randomized reverse grains must sound");

        // Warm start pre-rolls a full cloud on note-on, and Phase align stays stable/audible.
        let mut warm_params = params.clone();
        warm_params[0] = 0.5; // ~50 ms grains
        warm_params[8] = 1.0; // Warm start on
        let warm_control = Arc::new(ModuleControl::new(&state));
        let mut warm = GranularModule::new(Arc::clone(&warm_control));
        warm.configure(48_000.0, 256).expect("configure");
        let (left, right) = stereo_block(&mut warm, &warm_params, &note_on(60, 0.9), 256);
        assert!(left.iter().chain(right.iter()).all(|value| value.is_finite()));
        assert!(
            warm.grains.iter().filter(|grain| grain.active).count() > 1,
            "Warm start must start several grains on the first note sample"
        );
        let mut aligned_params = params.clone();
        aligned_params[4] = 1.0; // Phase align on
        aligned_params[7] = 0.0; // no position scatter for a stable phase
        let aligned_control = Arc::new(ModuleControl::new(&state));
        let mut aligned = GranularModule::new(Arc::clone(&aligned_control));
        aligned.configure(48_000.0, 256).expect("configure");
        let mut aligned_peak = 0.0f32;
        for block in 0..8 {
            let midi = if block == 0 {
                note_on(60, 0.9)
            } else {
                Vec::new()
            };
            let (left, right) = stereo_block(&mut aligned, &aligned_params, &midi, 256);
            assert!(left.iter().chain(right.iter()).all(|value| value.is_finite()));
            aligned_peak = aligned_peak.max(peak_of(&left)).max(peak_of(&right));
        }
        assert!(aligned_peak > 0.01, "Phase align must keep the cloud audible");

        // Root note transposition: with Root note C3, note 48 plays at original pitch and note
        // 60 plays one octave higher (roughly twice as many zero crossings on the test tone).
        let render_root_note = |key: u8| -> (usize, f32) {
            let mut root_params = ModuleState::default_for(ModuleKind::Granular).params;
            root_params[0] = 0.5; // ~50 ms grains
            root_params[1] = 0.95; // high free rate
            root_params[2] = 0.5;
            root_params[7] = 0.0; // no position scatter
            root_params[9] = 0.0; // no pitch scatter
            root_params[10] = 0.0; // no stereo scatter
            root_params[16] = 0.0; // Free grain sync
            let control = Arc::new(ModuleControl::new(&state));
            let mut root_module = GranularModule::new(Arc::clone(&control));
            root_module.configure(48_000.0, 256).expect("configure");
            let mut rendered = Vec::new();
            for block in 0..24 {
                let midi = if block == 0 {
                    note_on(key, 0.9)
                } else {
                    Vec::new()
                };
                let (left, _) = stereo_block(&mut root_module, &root_params, &midi, 256);
                rendered.extend_from_slice(&left);
            }
            (zero_crossings(&rendered), peak_of(&rendered))
        };
        let (low_crossings, low_peak) = render_root_note(48);
        let (high_crossings, high_peak) = render_root_note(60);
        assert!(low_peak > 0.01 && high_peak > 0.01);
        assert!(
            high_crossings as f32 > low_crossings as f32 * 1.5,
            "Root note C3: note 60 should be an octave above note 48 ({high_crossings} vs {low_crossings})"
        );

        // Polyphonic chords: every held note keeps its own grain stream and the cloud keeps
        // sounding when only one of the notes is released.
        for &key in &[64u8, 67] {
            let _ = stereo_block(&mut *module, &params, &note_on(key, 0.8), 256);
        }
        let _ = stereo_block(&mut *module, &params, &note_off(60), 256);
        let mut chord_peak = 0.0f32;
        for _ in 0..12 {
            let (left, right) = stereo_block(&mut *module, &params, &[], 256);
            assert!(left.iter().chain(right.iter()).all(|value| value.is_finite()));
            chord_peak = chord_peak.max(peak_of(&left)).max(peak_of(&right));
        }
        assert!(chord_peak > 0.005, "held chord notes must keep playing: {chord_peak}");

        // Releasing every note stops grain spawning; the last grains fade out naturally.
        let _ = stereo_block(&mut *module, &params, &note_off(64), 256);
        let _ = stereo_block(&mut *module, &params, &note_off(67), 256);
        let mut last = vec![0.0f32; 256];
        for _ in 0..160 {
            let (left, _) = stereo_block(&mut *module, &params, &[], 256);
            last = left;
        }
        assert!(
            peak_of(&last) < 1e-4,
            "releasing all notes must let the granular tail fade out (peak {})",
            peak_of(&last)
        );

        // Velocity scales the grain amplitude (soft note versus full-velocity note).
        let render_velocity = |velocity: f32| -> f32 {
            let control = Arc::new(ModuleControl::new(&state));
            let mut granular = create_builtin_module(ModuleKind::Granular, control);
            granular.configure(48_000.0, 256).expect("configure");
            let mut peak = 0.0f32;
            for block in 0..10 {
                let midi = if block == 0 {
                    note_on(60, velocity)
                } else {
                    Vec::new()
                };
                let (left, _) = stereo_block(&mut *granular, &params, &midi, 256);
                peak = peak.max(peak_of(&left));
            }
            peak
        };
        let soft = render_velocity(0.2);
        let loud = render_velocity(1.0);
        assert!(loud > 0.01 && soft > 0.0 && soft < loud * 0.75, "soft {soft} loud {loud}");

        // Empty sample: silence even with a held note, no panic.
        let empty_state = ModuleState::default_for(ModuleKind::Granular);
        let empty_control = Arc::new(ModuleControl::new(&empty_state));
        let mut empty = create_builtin_module(ModuleKind::Granular, empty_control);
        empty.configure(48_000.0, 256).expect("configure");
        let (left, _) = stereo_block(&mut *empty, &empty_state.params, &note_on(60, 1.0), 256);
        assert!(peak_of(&left) < 1e-6);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn granular_amplitude_envelope_velocity_and_width() {
        let path = write_test_sample("granular-env", 48_000);
        let mut state = ModuleState::default_for(ModuleKind::Granular);
        state.sample = path.to_string_lossy().into_owned();
        let note_on = |key: u8, velocity: f32| {
            vec![vec![MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key,
                velocity,
                note_id: None,
            }]]
        };
        let note_off = |key: u8| {
            vec![vec![MidiEvent::NoteOff {
                offset: 0,
                channel: 0,
                key,
                velocity: 0.0,
                note_id: None,
            }]]
        };
        let set_plain = |params: &mut Vec<f32>, id: u32, plain: f64| {
            params[id as usize - 1] =
                module_parameter_normalized(ModuleKind::Granular, id, plain);
        };
        let base_params = || {
            let mut params = state.params.clone();
            set_plain(&mut params, 1, 20.0); // 20 ms grains
            set_plain(&mut params, 2, 45.0); // free grain rate
            set_plain(&mut params, 3, 50.0); // centre position
            set_plain(&mut params, 8, 0.0); // no position random
            set_plain(&mut params, 10, 0.0); // no pitch random
            set_plain(&mut params, 11, 0.0); // no stereo random
            params[16] = 0.0; // Grain sync = Free
            params
        };

        // Amplitude envelope: slow attack ramps up, decay settles at sustain, note-off releases.
        let mut env_params = base_params();
        set_plain(&mut env_params, 20, 200.0); // Amp attack 200 ms
        set_plain(&mut env_params, 21, 50.0); // Amp decay 50 ms
        set_plain(&mut env_params, 22, 20.0); // Amp sustain 20 %
        set_plain(&mut env_params, 23, 100.0); // Amp release 100 ms
        let env_control = Arc::new(ModuleControl::new(&state));
        let mut env_module = GranularModule::new(Arc::clone(&env_control));
        env_module.configure(48_000.0, 256).expect("configure");
        let _ = stereo_block(&mut env_module, &env_params, &note_on(60, 1.0), 256);
        let held_note = env_module
            .notes
            .iter()
            .find(|note| note.active && note.held)
            .expect("held granular note");
        let after_attack_start = held_note.envelope_level;
        assert!(
            after_attack_start > 0.0 && after_attack_start < 0.1,
            "attack must start softly: {after_attack_start}"
        );
        assert_eq!(held_note.envelope_stage, GRANULAR_ENV_ATTACK);
        for _ in 0..60 {
            let _ = stereo_block(&mut env_module, &env_params, &[], 256);
        }
        let held_note = env_module
            .notes
            .iter()
            .find(|note| note.active && note.held)
            .expect("held granular note");
        assert!(
            (held_note.envelope_level - 0.2).abs() < 0.02,
            "envelope must settle at sustain 20 %: {}",
            held_note.envelope_level
        );
        let _ = stereo_block(&mut env_module, &env_params, &note_off(60), 256);
        for _ in 0..30 {
            let _ = stereo_block(&mut env_module, &env_params, &[], 256);
        }
        assert!(
            env_module
                .notes
                .iter()
                .all(|note| !note.active && note.envelope_level == 0.0),
            "release must let the granular note reach silence"
        );

        // Velocity knob scales the velocity sensitivity: 100 % gives a clear soft/loud difference,
        // 0 % makes both velocities identical.
        let render_velocity = |sensitivity: f64, velocity: f32| -> f32 {
            let mut params = base_params();
            set_plain(&mut params, 18, sensitivity);
            set_plain(&mut params, 20, 1.0);
            set_plain(&mut params, 21, 1.0);
            set_plain(&mut params, 22, 100.0);
            set_plain(&mut params, 23, 10.0);
            let control = Arc::new(ModuleControl::new(&state));
            let mut module = GranularModule::new(Arc::clone(&control));
            module.configure(48_000.0, 256).expect("configure");
            let mut peak = 0.0f32;
            for block in 0..12 {
                let midi = if block == 0 {
                    note_on(60, velocity)
                } else {
                    Vec::new()
                };
                let (left, _) = stereo_block(&mut module, &params, &midi, 256);
                peak = peak.max(peak_of(&left));
            }
            peak
        };
        let full_soft = render_velocity(100.0, 0.2);
        let full_loud = render_velocity(100.0, 1.0);
        let zero_soft = render_velocity(0.0, 0.2);
        let zero_loud = render_velocity(0.0, 1.0);
        assert!(
            full_loud > 0.01 && full_soft < full_loud * 0.35,
            "Velocity 100 % must scale soft notes: soft {full_soft}, loud {full_loud}"
        );
        assert!(
            (zero_soft - zero_loud).abs() < zero_loud * 0.05 + 1e-5,
            "Velocity 0 % must ignore note velocity: soft {zero_soft}, loud {zero_loud}"
        );

        // Width stereo expander: 0 % collapses to mono, 200 % doubles the side signal versus 100 %.
        let render_width = |width: f64| -> (f32, f32) {
            let mut params = base_params();
            set_plain(&mut params, 19, width);
            set_plain(&mut params, 11, 100.0); // Stereo Random 100 % to create side energy
            set_plain(&mut params, 20, 1.0);
            set_plain(&mut params, 21, 1.0);
            set_plain(&mut params, 22, 100.0);
            set_plain(&mut params, 23, 10.0);
            let control = Arc::new(ModuleControl::new(&state));
            let mut module = GranularModule::new(Arc::clone(&control));
            module.configure(48_000.0, 256).expect("configure");
            let mut side_energy = 0.0f32;
            let mut total = 0usize;
            for block in 0..16 {
                let midi = if block == 0 {
                    note_on(60, 0.9)
                } else {
                    Vec::new()
                };
                let (left, right) = stereo_block(&mut module, &params, &midi, 256);
                for (l, r) in left.iter().zip(right.iter()) {
                    let side = l - r;
                    side_energy += side * side;
                }
                total += left.len();
            }
            (side_energy / total.max(1) as f32, total as f32)
        };
        let (side_mono, _) = render_width(0.0);
        let (side_normal, _) = render_width(100.0);
        let (side_wide, _) = render_width(200.0);
        assert!(side_normal > 1e-4, "test signal must have stereo side energy");
        assert!(
            side_mono < 1e-8,
            "Width 0 % must collapse the stereo image to mono: {side_mono}"
        );
        assert!(
            (side_wide / side_normal - 4.0).abs() < 0.2,
            "Width 200 % must double the side amplitude (4x energy): {side_wide} vs {side_normal}"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn granular_release_respects_long_release_time() {
        let path = write_test_sample("granular-release", 48_000);
        let state = ModuleState {
            sample: path.to_string_lossy().into_owned(),
            ..ModuleState::default_for(ModuleKind::Granular)
        };
        let mut params = state.params.clone();
        let set_plain = |params: &mut Vec<f32>, id: u32, plain: f64| {
            params[id as usize - 1] =
                module_parameter_normalized(ModuleKind::Granular, id, plain);
        };
        set_plain(&mut params, 1, 20.0); // 20 ms grains
        set_plain(&mut params, 2, 45.0); // free grain rate
        set_plain(&mut params, 3, 50.0); // centre position
        set_plain(&mut params, 8, 0.0); // no position random
        set_plain(&mut params, 10, 0.0); // no pitch random
        set_plain(&mut params, 11, 0.0); // no stereo random
        params[16] = 0.0; // Grain sync = Free
        set_plain(&mut params, 20, 1.0); // fast attack
        set_plain(&mut params, 21, 1.0); // fast decay
        set_plain(&mut params, 22, 100.0); // full sustain
        set_plain(&mut params, 23, 2000.0); // 2 s release
        let note_on = |key: u8, velocity: f32| {
            vec![vec![MidiEvent::NoteOn {
                offset: 0,
                channel: 0,
                key,
                velocity,
                note_id: None,
            }]]
        };
        let note_off = |key: u8| {
            vec![vec![MidiEvent::NoteOff {
                offset: 0,
                channel: 0,
                key,
                velocity: 0.0,
                note_id: None,
            }]]
        };
        let control = Arc::new(ModuleControl::new(&state));
        let mut module = GranularModule::new(Arc::clone(&control));
        module.configure(48_000.0, 256).expect("configure");
        for block in 0..20 {
            let midi = if block == 0 {
                note_on(60, 1.0)
            } else {
                Vec::new()
            };
            let _ = stereo_block(&mut module, &params, &midi, 256);
        }
        let held_note = module
            .notes
            .iter()
            .find(|note| note.active && note.held)
            .expect("held note");
        assert!(
            held_note.envelope_level > 0.95,
            "sustain level must be reached before note-off: {}",
            held_note.envelope_level
        );

        let mut peak_half_second = 0.0f32;
        let mut peak_late_release = 0.0f32;
        let mut last_peak = 0.0f32;
        for block in 0..440 {
            let midi = if block == 0 {
                note_off(60)
            } else {
                Vec::new()
            };
            let (left, right) = stereo_block(&mut module, &params, &midi, 256);
            let peak = peak_of(&left).max(peak_of(&right));
            let time = (block + 1) as f32 * 256.0 / 48_000.0;
            if (0.4..=0.6).contains(&time) {
                peak_half_second = peak_half_second.max(peak);
            }
            if (1.4..=1.6).contains(&time) {
                peak_late_release = peak_late_release.max(peak);
            }
            last_peak = peak;
        }
        assert!(
            peak_half_second > 0.01,
            "2000 ms release must keep sounding 0.5 s after note-off (peak {peak_half_second})"
        );
        assert!(
            peak_late_release > 0.005,
            "2000 ms release must still be audible 1.5 s after note-off (peak {peak_late_release})"
        );
        assert!(
            last_peak < 1e-4,
            "release must reach silence after 2 s (last peak {last_peak})"
        );
        assert!(
            module.notes.iter().all(|note| !note.active),
            "released note must finish its envelope"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sampler_reports_stretch_latency_and_rejects_huge_blocks() {
        let state = ModuleState::default_for(ModuleKind::Sampler);
        let control = Arc::new(ModuleControl::new(&state));
        let mut sampler = create_builtin_module(ModuleKind::Sampler, Arc::clone(&control));
        sampler.configure(48_000.0, 256).expect("configure");
        assert_eq!(sampler.latency_samples(), 0, "no stretch latency when disabled");
        control.set_parameter(7, 1.0);
        let latency = sampler.latency_samples();
        assert!(
            latency > 0,
            "enabling time stretch must report the Stretch engine latency"
        );
        assert!(
            sampler.configure(48_000.0, 1 << 20).is_err(),
            "the Sampler must reject a maximum block size that would exhaust memory"
        );
        assert!(sampler.configure(48_000.0, 4096).is_ok());
    }

    #[test]
    fn sampler_timestretch_applies_midi_at_its_sample_offset() {
        let path = write_test_sample("sampler_stretch_offset", 9_600);
        let mut state = ModuleState::default_for(ModuleKind::Sampler);
        state.sample = path.to_string_lossy().into_owned();
        state.set_parameter(7, 1.0); // time stretch enabled
        let control = Arc::new(ModuleControl::new(&state));
        let mut sampler = create_builtin_module(ModuleKind::Sampler, Arc::clone(&control));
        sampler.configure(48_000.0, 512).expect("configure");
        let params = state.params.clone();
        let late_note = vec![vec![MidiEvent::NoteOn {
            offset: 400,
            channel: 0,
            key: 60,
            velocity: 1.0,
            note_id: None,
        }]];
        let (first, _) = stereo_block(&mut *sampler, &params, &late_note, 512);
        let early_peak = first[..400]
            .iter()
            .fold(0.0f32, |max, value| max.max(value.abs()));
        assert!(
            early_peak < 1e-4,
            "a note-on at offset 400 must stay silent before its offset, got peak {early_peak}"
        );
        let mut later_peak = 0.0f32;
        for _ in 0..8 {
            let (left, _) = stereo_block(&mut *sampler, &params, &[], 512);
            later_peak = later_peak.max(peak_of(&left));
        }
        assert!(
            later_peak > 0.01,
            "the delayed note must sound in the following blocks, got {later_peak}"
        );
        let _ = std::fs::remove_file(path);
    }
}
