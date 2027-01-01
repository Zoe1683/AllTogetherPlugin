//! Console test binary for `host-core`: loads a VST3 plugin, lists its classes, then processes a
//! generated sine wave and prints input/output levels.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use host_core::{
    list_clap_classes, list_vst3_classes, load_plugin, plugin_format_from_path, AudioBusInfo,
    AudioInputBus, AudioOutputBus, HostError, PluginFormat, PluginInstance, PluginParamInfo,
    ProcessBuffers,
};

const USAGE: &str = "\
Usage: host-cli [options] <chemin.vst3|chemin.clap>

Charge un plugin VST3 ou CLAP (bundle Nom.vst3, binaire .vst3 ou fichier .clap), liste ses
classes, affiche ses bus et ses paramètres, puis traite quelques blocs d'un sinus et affiche les
niveaux d'entrée et de sortie.

Options :
  --list-only              liste les classes et s'arrête
  --all-params             affiche aussi les paramètres masqués (ex. mapping MIDI)
  --sample-rate <Hz>       fréquence d'échantillonnage (défaut 48000)
  --block-size <n>         taille de bloc en échantillons (défaut 512)
  --blocks <n>             nombre de blocs à traiter (défaut 16)
  --freq <Hz>              fréquence du sinus d'entrée (défaut 1000)
  --amplitude <x>          amplitude de crête du sinus (défaut 0.5)
  --param <nom|id|index>   paramètre à régler avant le traitement
  --value <0..1>           valeur normalisée du paramètre
  --plain <v>              valeur brute du paramètre (convertie par le plugin)
  -h, --help               affiche cette aide

Exemples (gain, +6 dB = gain linéaire 2.0) :
  host-cli target\\bundled\\gain.vst3 --param gain --plain 2.0
  host-cli target\\bundled\\gain.clap --param gain --plain 2.0
";

#[derive(Debug)]
struct Options {
    path: PathBuf,
    sample_rate: f64,
    block_size: usize,
    blocks: usize,
    freq: f64,
    amplitude: f64,
    param: Option<String>,
    value: Option<f64>,
    plain: Option<f64>,
    list_only: bool,
    all_params: bool,
}

impl Options {
    fn defaults(path: PathBuf) -> Self {
        Self {
            path,
            sample_rate: 48_000.0,
            block_size: 512,
            blocks: 16,
            freq: 1_000.0,
            amplitude: 0.5,
            param: None,
            value: None,
            plain: None,
            list_only: false,
            all_params: false,
        }
    }
}

#[derive(Debug)]
enum ParsedArgs {
    Run(Options),
    Help,
}

fn parse_args_from<I>(args: I) -> Result<ParsedArgs, String>
where
    I: IntoIterator,
    I::Item: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    let mut path: Option<PathBuf> = None;
    let mut opts = Options::defaults(PathBuf::new());

    while let Some(arg_os) = iter.next() {
        // Non-Unicode arguments are accepted as the positional plugin path (paths are OS
        // strings), but rejected as option values instead of panicking like `env::args()`.
        let Some(arg) = arg_os.to_str().map(str::to_owned) else {
            if path.is_some() {
                return Err(format!(
                    "chemin en trop : '{}'",
                    arg_os.to_string_lossy()
                ));
            }
            path = Some(PathBuf::from(arg_os));
            continue;
        };
        let mut next_value = |name: &str| -> Result<String, String> {
            let value = iter
                .next()
                .ok_or_else(|| format!("option {name} attend une valeur"))?;
            value
                .into_string()
                .map_err(|_| format!("valeur non Unicode invalide pour {name}"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParsedArgs::Help),
            "--list-only" => opts.list_only = true,
            "--all-params" => opts.all_params = true,
            "--sample-rate" | "-r" => {
                let raw = next_value("--sample-rate")?;
                opts.sample_rate = raw
                    .parse::<f64>()
                    .map_err(|_| format!("fréquence d'échantillonnage invalide : '{raw}'"))?;
            }
            "--block-size" | "-b" => {
                let raw = next_value("--block-size")?;
                opts.block_size = raw
                    .parse::<usize>()
                    .map_err(|_| format!("taille de bloc invalide : '{raw}'"))?;
            }
            "--blocks" | "-n" => {
                let raw = next_value("--blocks")?;
                opts.blocks = raw
                    .parse::<usize>()
                    .map_err(|_| format!("nombre de blocs invalide : '{raw}'"))?;
            }
            "--freq" | "-f" => {
                let raw = next_value("--freq")?;
                opts.freq = raw
                    .parse::<f64>()
                    .map_err(|_| format!("fréquence invalide : '{raw}'"))?;
            }
            "--amplitude" | "-a" => {
                let raw = next_value("--amplitude")?;
                opts.amplitude = raw
                    .parse::<f64>()
                    .map_err(|_| format!("amplitude invalide : '{raw}'"))?;
            }
            "--param" | "-p" => {
                opts.param = Some(next_value("--param")?);
            }
            "--value" | "-v" => {
                let raw = next_value("--value")?;
                opts.value = Some(
                    raw.parse::<f64>()
                        .map_err(|_| format!("valeur normalisée invalide : '{raw}'"))?,
                );
            }
            "--plain" => {
                let raw = next_value("--plain")?;
                opts.plain = Some(
                    raw.parse::<f64>()
                        .map_err(|_| format!("valeur brute invalide : '{raw}'"))?,
                );
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("option inconnue : '{other}'"));
            }
            _ => {
                if path.is_some() {
                    return Err(format!("chemin en trop : '{arg}'"));
                }
                path = Some(PathBuf::from(arg));
            }
        }
    }

    let path = path.ok_or_else(|| "aucun chemin de plugin fourni".to_string())?;
    opts.path = path;

    if opts.sample_rate <= 0.0 || !opts.sample_rate.is_finite() {
        return Err("fréquence d'échantillonnage invalide (nombre fini > 0 attendu)".into());
    }
    if opts.block_size == 0 {
        return Err("la taille de bloc doit être >= 1".into());
    }
    if opts.blocks == 0 {
        return Err("le nombre de blocs doit être >= 1".into());
    }
    if opts.freq < 0.0 || !opts.freq.is_finite() {
        return Err("fréquence de sinus invalide (nombre fini >= 0 attendu)".into());
    }
    if opts.amplitude < 0.0 || !opts.amplitude.is_finite() {
        return Err("amplitude invalide (nombre fini >= 0 attendu)".into());
    }
    if (opts.value.is_some() || opts.plain.is_some()) && opts.param.is_none() {
        return Err("--value et --plain exigent --param".into());
    }
    if opts.value.is_some() && opts.plain.is_some() {
        return Err("--value et --plain sont incompatibles".into());
    }
    if let Some(value) = opts.value {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err("valeur normalisée invalide (nombre fini dans 0..=1 attendu)".into());
        }
    }
    if let Some(plain) = opts.plain {
        if !plain.is_finite() {
            return Err("valeur brute invalide (nombre fini attendu)".into());
        }
    }

    Ok(ParsedArgs::Run(opts))
}

fn format_parameter(p: &PluginInstanceInfo) -> String {
    let mut line = format!(
        "  [{}] id={} \"{}\" default={:.4}",
        p.index, p.info.id, p.info.title, p.info.default_normalized
    );
    if !p.info.units.is_empty() {
        line.push_str(&format!(" unité=\"{}\"", p.info.units));
    }
    if p.info.step_count > 0 {
        line.push_str(&format!(" pas={}", p.info.step_count));
    }
    if !p.current.is_finite() {
        line.push_str(" valeur=courante indisponible");
    } else {
        line.push_str(&format!(" valeur actuelle={:.4}", p.current));
        if !p.current_display.is_empty() {
            line.push_str(&format!(" ({})", p.current_display));
        }
    }
    if p.info.read_only {
        line.push_str(" [lecture seule]");
    }
    if p.info.hidden {
        line.push_str(" [masqué]");
    }
    line
}

struct PluginInstanceInfo {
    index: usize,
    info: PluginParamInfo,
    current: f64,
    current_display: String,
}

fn collect_parameters(plugin: &dyn PluginInstance) -> Result<Vec<PluginInstanceInfo>, HostError> {
    let mut out = Vec::with_capacity(plugin.parameter_count());
    for index in 0..plugin.parameter_count() {
        let info = plugin.parameter_info(index)?;
        let current = plugin.parameter_value(info.id).unwrap_or(f64::NAN);
        let current_display = if current.is_finite() {
            plugin
                .parameter_display(info.id, current)
                .unwrap_or_default()
        } else {
            String::new()
        };
        out.push(PluginInstanceInfo {
            index,
            info,
            current,
            current_display,
        });
    }
    Ok(out)
}

fn find_parameter(
    plugin: &dyn PluginInstance,
    selector: &str,
) -> Result<PluginParamInfo, HostError> {
    let count = plugin.parameter_count();
    let mut params = Vec::with_capacity(count);
    for index in 0..count {
        params.push(plugin.parameter_info(index)?);
    }

    let trimmed = selector.trim();
    let lower = trimmed.to_lowercase();

    if let Some(param) = params.iter().find(|p| {
        p.title.to_lowercase() == lower || p.short_title.to_lowercase() == lower
    }) {
        return Ok(param.clone());
    }
    if let Ok(number) = trimmed.parse::<u32>() {
        if let Some(param) = params.iter().find(|p| p.id == number) {
            return Ok(param.clone());
        }
        if let Some(param) = params.get(number as usize) {
            return Ok(param.clone());
        }
    }

    let matches: Vec<&PluginParamInfo> = params
        .iter()
        .filter(|p| {
            p.title.to_lowercase().contains(&lower)
                || p.short_title.to_lowercase().contains(&lower)
        })
        .collect();
    if matches.len() == 1 {
        return Ok(matches[0].clone());
    }
    if matches.len() > 1 {
        let names: Vec<String> = matches
            .iter()
            .map(|p| format!("\"{}\" (id={})", p.title, p.id))
            .collect();
        return Err(HostError::Other(format!(
            "le sélecteur de paramètre '{selector}' est ambigu : {}",
            names.join(", ")
        )));
    }

    let available: Vec<String> = params
        .iter()
        .map(|p| format!("\"{}\" (id={})", p.title, p.id))
        .collect();
    Err(HostError::Other(format!(
        "aucun paramètre ne correspond à '{selector}'. Disponibles : {}",
        if available.is_empty() {
            "(aucun)".to_string()
        } else {
            available.join(", ")
        }
    )))
}

fn format_buses(buses: &[AudioBusInfo]) -> String {
    if buses.is_empty() {
        return "  (aucun)\n".to_string();
    }
    let mut out = String::new();
    for (index, bus) in buses.iter().enumerate() {
        let kind = if bus.is_main { "principale" } else { "auxiliaire" };
        let name = if bus.name.is_empty() {
            "(sans nom)"
        } else {
            bus.name.as_str()
        };
        out.push_str(&format!(
            "  [{index}] \"{name}\" : {} canal/canaux ({kind})\n",
            bus.channel_count
        ));
    }
    out
}

fn format_midi_ports(ports: &[host_core::MidiPortInfo]) -> String {
    if ports.is_empty() {
        return "  (aucun)\n".to_string();
    }
    let mut out = String::new();
    for (index, port) in ports.iter().enumerate() {
        let kind = if port.is_main { "principale" } else { "auxiliaire" };
        let name = if port.name.is_empty() {
            "(sans nom)"
        } else {
            port.name.as_str()
        };
        out.push_str(&format!("  [{index}] \"{name}\" ({kind})\n"));
    }
    out
}

fn rms_and_peak(buses: &[Vec<Vec<f32>>]) -> (f64, f64) {
    let mut sum_squares = 0.0f64;
    let mut peak = 0.0f32;
    let mut count = 0usize;
    for bus in buses {
        for channel in bus {
            for &sample in channel {
                let sample64 = sample as f64;
                sum_squares += sample64 * sample64;
                peak = peak.max(sample.abs());
                count += 1;
            }
        }
    }
    let rms = if count > 0 {
        (sum_squares / count as f64).sqrt()
    } else {
        0.0
    };
    (rms, peak as f64)
}

fn to_dbfs(linear: f64) -> f64 {
    if linear > 0.0 {
        20.0 * linear.log10()
    } else {
        f64::NEG_INFINITY
    }
}

fn format_db(value: f64) -> String {
    if value.is_finite() {
        format!("{value:7.2}")
    } else {
        "   -inf".to_string()
    }
}

fn run(opts: Options) -> Result<(), HostError> {
    let is_clap = matches!(plugin_format_from_path(&opts.path), Some(PluginFormat::Clap));
    println!("Plugin : {}", opts.path.display());
    if is_clap {
        let classes = list_clap_classes(&opts.path)?;
        println!("Classes exportées ({}):", classes.len());
        for (index, class) in classes.iter().enumerate() {
            println!("  [{index}] \"{}\"", class.name);
            println!("        id           : {}", class.id);
            if !class.vendor.is_empty() || !class.version.is_empty() {
                println!(
                    "        fabricant : {}   version : {}",
                    class.vendor, class.version
                );
            }
            if !class.features.is_empty() {
                println!("        caractéristiques : {}", class.features.join(", "));
            }
            if !class.description.is_empty() {
                println!("        description : {}", class.description);
            }
        }
    } else {
        let classes = list_vst3_classes(&opts.path)?;
        println!("Classes exportées ({}):", classes.len());
        for (index, class) in classes.iter().enumerate() {
            println!("  [{index}] \"{}\"", class.name);
            println!("        catégorie : {}", class.category);
            println!("        cid       : {}", class.cid_hex());
            if !class.vendor.is_empty() || !class.version.is_empty() {
                println!(
                    "        fabricant : {}   version : {}",
                    class.vendor, class.version
                );
            }
            if !class.sub_categories.is_empty() {
                println!("        sous-catégories : {}", class.sub_categories);
            }
        }
    }
    if opts.list_only {
        return Ok(());
    }

    let mut plugin: Box<dyn PluginInstance> = load_plugin(&opts.path)?;
    let info = plugin.info().clone();
    println!();
    println!(
        "Instance chargée : \"{}\" ({}, version {}, fabricant \"{}\")",
        info.name,
        info.format.as_str(),
        info.version,
        info.vendor
    );
    println!("Binaire : {}", info.path.display());
    println!("Latence annoncée : {} échantillon(s)", plugin.latency_samples());
    println!("Entrées audio :");
    print!("{}", format_buses(plugin.audio_input_buses()));
    println!("Sorties audio :");
    print!("{}", format_buses(plugin.audio_output_buses()));
    println!("Entrées MIDI :");
    print!("{}", format_midi_ports(plugin.midi_input_ports()));
    println!("Sorties MIDI :");
    print!("{}", format_midi_ports(plugin.midi_output_ports()));

    let parameters = collect_parameters(plugin.as_ref())?;
    let hidden_count = parameters.iter().filter(|p| p.info.hidden).count();
    if hidden_count > 0 && !opts.all_params {
        println!(
            "Paramètres ({} affichés / {} au total ; {} masqué(s), utilisez --all-params) :",
            parameters.len() - hidden_count,
            parameters.len(),
            hidden_count
        );
        for parameter in parameters.iter().filter(|p| !p.info.hidden) {
            println!("{}", format_parameter(parameter));
        }
    } else {
        println!("Paramètres ({}):", parameters.len());
        for parameter in &parameters {
            println!("{}", format_parameter(parameter));
        }
    }

    let mut applied: Option<(String, ParamIdInfo)> = None;
    if let Some(selector) = &opts.param {
        let param = find_parameter(plugin.as_ref(), selector)?;
        let normalized = if let Some(value) = opts.value {
            value
        } else if let Some(plain) = opts.plain {
            plugin.parameter_plain_to_normalized(param.id, plain)?
        } else {
            return Err(HostError::Other(
                "--param exige --value ou --plain pour régler le paramètre".into(),
            ));
        };
        plugin.set_parameter(param.id, normalized)?;
        let display = plugin
            .parameter_display(param.id, normalized)
            .unwrap_or_else(|_| normalized.to_string());
        let plain = plugin.parameter_normalized_to_plain(param.id, normalized)?;
        let readback = plugin.parameter_value(param.id)?;
        println!();
        println!(
            "Paramètre réglé : \"{}\" (id={}) : normalisé={:.6}, affichage=\"{}\", valeur brute={:.6} (relu={:.6})",
            param.title, param.id, normalized, display, plain, readback
        );
        applied = Some((
            display,
            ParamIdInfo {
                plain,
                normalized,
            },
        ));
    }

    // Configure first: some plugins negotiate their bus layout during activation and
    // `configure()` refreshes the declared buses, so buffers must be sized afterwards.
    plugin.configure(opts.sample_rate, opts.block_size)?;
    let input_layout = plugin.audio_input_buses().to_vec();
    let output_layout = plugin.audio_output_buses().to_vec();
    let mut input_data: Vec<Vec<Vec<f32>>> = input_layout
        .iter()
        .map(|bus| vec![vec![0.0f32; opts.block_size]; bus.channel_count])
        .collect();
    let mut output_data: Vec<Vec<Vec<f32>>> = output_layout
        .iter()
        .map(|bus| vec![vec![0.0f32; opts.block_size]; bus.channel_count])
        .collect();

    plugin.start()?;
    println!(
        "Latence après démarrage (activation + traitement actif) : {} échantillon(s)",
        plugin.latency_samples()
    );
    println!();
    println!(
        "Traitement : {} bloc(s) de {} échantillons à {:.0} Hz, sinus {:.1} Hz, amplitude {:.3}",
        opts.blocks, opts.block_size, opts.sample_rate, opts.freq, opts.amplitude
    );

    let two_pi = std::f64::consts::TAU;
    let mut sample_index: u64 = 0;
    let mut total_in_sq = 0.0f64;
    let mut total_out_sq = 0.0f64;
    let in_channel_count: usize = input_layout.iter().map(|b| b.channel_count).sum();
    let out_channel_count: usize = output_layout.iter().map(|b| b.channel_count).sum();
    let in_samples_per_block = (opts.block_size * in_channel_count) as f64;
    let out_samples_per_block = (opts.block_size * out_channel_count) as f64;
    let mut total_in_peak = 0.0f64;
    let mut total_out_peak = 0.0f64;
    let mut last_in_rms = 0.0f64;
    let mut last_out_rms = 0.0f64;

    for block in 0..opts.blocks {
        for bus in &mut input_data {
            for channel in bus {
                for (offset, sample) in channel.iter_mut().enumerate() {
                    let n = sample_index + offset as u64;
                    let value = (two_pi * opts.freq * (n as f64) / opts.sample_rate).sin()
                        * opts.amplitude;
                    *sample = value as f32;
                }
            }
        }
        for bus in &mut output_data {
            for channel in bus {
                channel.fill(0.0);
            }
        }

        {
            let in_channel_refs: Vec<Vec<&[f32]>> = input_data
                .iter()
                .map(|bus| bus.iter().map(|channel| channel.as_slice()).collect())
                .collect();
            let mut out_channel_refs: Vec<Vec<&mut [f32]>> = output_data
                .iter_mut()
                .map(|bus| {
                    bus.iter_mut()
                        .map(|channel| channel.as_mut_slice())
                        .collect()
                })
                .collect();
            let input_buses: Vec<AudioInputBus<'_>> = in_channel_refs
                .iter()
                .map(|channels| AudioInputBus {
                    channels: channels.as_slice(),
                })
                .collect();
            let mut output_buses: Vec<AudioOutputBus<'_>> = out_channel_refs
                .iter_mut()
                .map(|channels| AudioOutputBus {
                    channels: channels.as_mut_slice(),
                })
                .collect();
            let mut midi_out = Vec::new();
            let mut buffers = ProcessBuffers {
                num_samples: opts.block_size,
                inputs: &input_buses,
                outputs: &mut output_buses,
                midi_in: &[],
                midi_out: &mut midi_out,
                param_changes: &[],
                transport: Default::default(),
            };
            plugin.process(&mut buffers)?;
        }

        sample_index += opts.block_size as u64;

        let (in_rms, in_peak) = rms_and_peak(&input_data);
        let (out_rms, out_peak) = rms_and_peak(&output_data);
        last_in_rms = in_rms;
        last_out_rms = out_rms;
        total_in_sq += in_rms * in_rms * in_samples_per_block;
        total_out_sq += out_rms * out_rms * out_samples_per_block;
        total_in_peak = total_in_peak.max(in_peak);
        total_out_peak = total_out_peak.max(out_peak);

        println!(
            "  bloc {:2}/{:2} : entrée RMS={} dBFS pic={} dBFS | sortie RMS={} dBFS pic={} dBFS",
            block + 1,
            opts.blocks,
            format_db(to_dbfs(in_rms)),
            format_db(to_dbfs(in_peak)),
            format_db(to_dbfs(out_rms)),
            format_db(to_dbfs(out_peak))
        );
    }

    let in_samples = in_samples_per_block * opts.blocks as f64;
    let out_samples = out_samples_per_block * opts.blocks as f64;
    let in_total_rms = if in_samples > 0.0 {
        (total_in_sq / in_samples).sqrt()
    } else {
        0.0
    };
    let out_total_rms = if out_samples > 0.0 {
        (total_out_sq / out_samples).sqrt()
    } else {
        0.0
    };
    let measured_gain = if in_total_rms > 0.0 {
        out_total_rms / in_total_rms
    } else {
        0.0
    };
    let last_gain = if last_in_rms > 0.0 {
        last_out_rms / last_in_rms
    } else {
        0.0
    };

    println!();
    println!("Résumé ({} blocs) :", opts.blocks);
    println!(
        "  entrée : RMS={} dBFS, pic={} dBFS",
        format_db(to_dbfs(in_total_rms)),
        format_db(to_dbfs(total_in_peak))
    );
    println!(
        "  sortie : RMS={} dBFS, pic={} dBFS",
        format_db(to_dbfs(out_total_rms)),
        format_db(to_dbfs(total_out_peak))
    );
    if in_total_rms > 0.0 {
        println!(
            "  gain mesuré (RMS sortie / RMS entrée) : {:.6} ({} dB)",
            measured_gain,
            format_db(to_dbfs(measured_gain))
        );
        println!(
            "  gain mesuré sur le dernier bloc     : {:.6} ({} dB)",
            last_gain,
            format_db(to_dbfs(last_gain))
        );
    } else {
        println!("  gain mesuré : n/a (aucun signal d'entrée)");
    }
    if let Some((display, info)) = &applied {
        println!(
            "  paramètre appliqué : affichage=\"{}\", valeur brute={:.6}, normalisé={:.6}",
            display, info.plain, info.normalized
        );
    }

    plugin.stop();
    println!();
    println!("Plugin arrêté et déchargé proprement.");
    Ok(())
}

struct ParamIdInfo {
    plain: f64,
    normalized: f64,
}

fn main() -> ExitCode {
    let parsed = match parse_args_from(std::env::args_os().skip(1)) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("Erreur : {message}");
            eprintln!();
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let opts = match parsed {
        ParsedArgs::Help => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        ParsedArgs::Run(opts) => opts,
    };
    match run(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Erreur : {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rms_of_half_amplitude_sine_is_amplitude_over_sqrt_2() {
        // 480 samples = 10 exact periods of the 1 kHz sine at 48 kHz.
        let block = 480usize;
        let amplitude = 0.5f64;
        let two_pi = std::f64::consts::TAU;
        let channel: Vec<f32> = (0..block)
            .map(|n| {
                ((two_pi * 1000.0 * n as f64 / 48_000.0).sin() * amplitude) as f32
            })
            .collect();
        let buses = vec![vec![channel.clone(), channel]];
        let (rms, peak) = rms_and_peak(&buses);
        let expected_rms = amplitude / 2.0f64.sqrt();
        assert!((rms - expected_rms).abs() < 1e-3, "rms={rms}");
        assert!((peak - amplitude).abs() < 1e-3, "peak={peak}");
    }

    #[test]
    fn dbfs_conversion_matches_reference_values() {
        assert!((to_dbfs(1.0) - 0.0).abs() < 1e-9);
        assert!((to_dbfs(0.5) + 6.020_599_9).abs() < 1e-4);
        assert!(to_dbfs(0.0).is_infinite() && to_dbfs(0.0).is_sign_negative());
    }

    #[test]
    fn parses_options_and_rejects_bad_ones() {
        let args = vec![
            "gain.vst3".to_string(),
            "--param".to_string(),
            "gain".to_string(),
            "--value".to_string(),
            "0.6".to_string(),
            "--blocks".to_string(),
            "4".to_string(),
        ];
        let ParsedArgs::Run(opts) = parse_args_from(args).expect("parse") else {
            panic!("expected run options");
        };
        assert_eq!(opts.path, PathBuf::from("gain.vst3"));
        assert_eq!(opts.blocks, 4);
        assert_eq!(opts.block_size, 512);
        assert_eq!(opts.param.as_deref(), Some("gain"));
        assert_eq!(opts.value, Some(0.6));

        let err = parse_args_from(vec![
            "gain.vst3".to_string(),
            "--value".to_string(),
            "0.5".to_string(),
        ])
        .expect_err("value without param must fail");
        assert!(err.contains("--param"), "{err}");

        let err = parse_args_from(vec!["gain.vst3".to_string(), "--bogus".to_string()])
            .expect_err("unknown option must fail");
        assert!(err.contains("inconnue"), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn non_unicode_arguments_do_not_panic() {
        use std::os::windows::ffi::OsStringExt;
        let bad = OsString::from_wide(&[0x0078, 0xD800]);
        // Non-Unicode positional path is preserved exactly.
        let ParsedArgs::Run(opts) =
            parse_args_from(vec![bad.clone()]).expect("non-Unicode path should parse")
        else {
            panic!("expected run options");
        };
        assert_eq!(opts.path, PathBuf::from(&bad));
        // Non-Unicode option value produces a clean error instead of panicking.
        let err = parse_args_from(vec![
            OsString::from("--param"),
            bad,
            OsString::from("gain.vst3"),
        ])
        .expect_err("non-Unicode option value must fail");
        assert!(err.contains("non Unicode"), "{err}");
    }

    #[test]
    fn finds_parameter_by_name_id_and_index() {
        struct Dummy;
        impl PluginInstance for Dummy {
            fn info(&self) -> &host_core::InstanceInfo {
                unreachable!()
            }
            fn audio_input_buses(&self) -> &[AudioBusInfo] {
                &[]
            }
            fn audio_output_buses(&self) -> &[AudioBusInfo] {
                &[]
            }
            fn configure(&mut self, _: f64, _: usize) -> host_core::Result<()> {
                Ok(())
            }
            fn start(&mut self) -> host_core::Result<()> {
                Ok(())
            }
            fn process(&mut self, _: &mut ProcessBuffers<'_>) -> host_core::Result<()> {
                Ok(())
            }
            fn stop(&mut self) {}
            fn latency_samples(&self) -> u32 {
                0
            }
            fn parameter_count(&self) -> usize {
                2
            }
            fn parameter_info(&self, index: usize) -> host_core::Result<PluginParamInfo> {
                let (id, title) = if index == 0 {
                    (42, "Gain")
                } else {
                    (77, "Mix")
                };
                Ok(PluginParamInfo {
                    id,
                    title: title.to_string(),
                    short_title: title.to_string(),
                    units: String::new(),
                    step_count: 0,
                    default_normalized: 0.5,
                    can_automate: true,
                    read_only: false,
                    hidden: false,
                    is_bypass: false,
                })
            }
            fn parameter_value(&self, _: u32) -> host_core::Result<f64> {
                Ok(0.5)
            }
            fn set_parameter(&mut self, _: u32, _: f64) -> host_core::Result<()> {
                Ok(())
            }
            fn set_parameter_edit_callback(
                &mut self,
                _: Option<host_core::ParameterEditCallback>,
            ) {
            }
            fn parameter_display(&self, _: u32, _: f64) -> host_core::Result<String> {
                Ok(String::new())
            }
            fn parameter_normalized_to_plain(&self, _: u32, n: f64) -> host_core::Result<f64> {
                Ok(n)
            }
            fn parameter_plain_to_normalized(&self, _: u32, p: f64) -> host_core::Result<f64> {
                Ok(p)
            }
            fn state(&self) -> host_core::Result<Vec<u8>> {
                Ok(Vec::new())
            }
            fn set_state(&mut self, _: &[u8]) -> host_core::Result<()> {
                Ok(())
            }
            fn has_editor(&self) -> bool {
                false
            }
            fn open_editor(&mut self) -> host_core::Result<()> {
                Ok(())
            }
            fn close_editor(&mut self) -> host_core::Result<()> {
                Ok(())
            }
        }

        let dummy = Dummy;
        assert_eq!(find_parameter(&dummy, "gain").unwrap().id, 42);
        assert_eq!(find_parameter(&dummy, "MIX").unwrap().id, 77);
        assert_eq!(find_parameter(&dummy, "42").unwrap().id, 42);
        assert_eq!(find_parameter(&dummy, "1").unwrap().id, 77);
        assert!(find_parameter(&dummy, "zzz").is_err());
    }
}
