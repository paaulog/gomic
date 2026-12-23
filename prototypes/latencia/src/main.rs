//! PROTÓTIPO DESCARTÁVEL (ticket #3). Não é código de produção: sem testes, sem tratamento de erro caprichado.
//!
//! Pergunta que responde: quanto atraso o caminho microfone -> processamento -> VB-CABLE acrescenta
//! em relação a usar o microfone direto?
//!
//! Como mede: o mesmo processo grava o microfone direto (referência) e o "CABLE Output" (o que o
//! Discord ouviria). A pessoa fala por alguns segundos e a correlação entre as duas gravações,
//! alinhadas no relógio do PC, dá o atraso acrescentado. Dois relógios são usados e comparados:
//! a hora em que cada bloco chega ao programa e o carimbo de captura do WASAPI.

use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const SR: u32 = 48_000;
const HOP: usize = 480; // 10 ms a 48 kHz: quadro do RNNoise e salto do DeepFilterNet
const SKIP_CBS: usize = 50; // ignora o começo dos streams (instável) ao ancorar relógios

// ---------------------------------------------------------------- opções

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Bypass,
    Rnnoise,
    Dfn,
    DfnLl,
}

struct Opts {
    mode: Mode,
    seconds: f32,
    prefill_ms: f32,
    mic: Option<String>,
    model: Option<PathBuf>,
    out_dir: PathBuf,
}

impl Opts {
    fn parse(args: &[String]) -> Result<Self> {
        let mut o = Opts {
            mode: Mode::Bypass,
            seconds: 15.0,
            prefill_ms: 10.0,
            mic: None,
            model: None,
            out_dir: PathBuf::from("saidas"),
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut val = || it.next().cloned().ok_or_else(|| anyhow!("falta valor para {a}"));
            match a.as_str() {
                "--modo" => {
                    o.mode = match val()?.as_str() {
                        "bypass" => Mode::Bypass,
                        "rnnoise" => Mode::Rnnoise,
                        "dfn" => Mode::Dfn,
                        "dfn-ll" => Mode::DfnLl,
                        m => bail!("modo desconhecido: {m}"),
                    }
                }
                "--segundos" => o.seconds = val()?.parse()?,
                "--prefill-ms" => o.prefill_ms = val()?.parse()?,
                "--mic" => o.mic = Some(val()?),
                "--modelo" => o.model = Some(PathBuf::from(val()?)),
                "--saida" => o.out_dir = PathBuf::from(val()?),
                x => bail!("opção desconhecida: {x}"),
            }
        }
        Ok(o)
    }
}

fn print_help() {
    println!(
        "PROTÓTIPO de latência do gomic (ticket #3)

USO
  prototipo-latencia dispositivos
  prototipo-latencia medir [--modo bypass|rnnoise|dfn|dfn-ll] [--segundos 15]
                           [--prefill-ms 10] [--mic \"parte do nome\"] [--modelo arquivo.tar.gz]

MODOS
  bypass   sem supressão (só mede o caminho até o VB-CABLE)
  rnnoise  RNNoise (nnnoiseless), candidato ao modo Baixa latência
  dfn      DeepFilterNet3 padrão, candidato ao modo Qualidade
  dfn-ll   DeepFilterNet3 low latency (modelo sem look-ahead)"
    );
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("dispositivos") => devices(),
        Some("medir") => run(Opts::parse(&args[1..])?),
        Some("testar-modelos") => bench(),
        _ => {
            print_help();
            Ok(())
        }
    }
}

// ---------------------------------------------------------------- dispositivos

fn describe(cfg: Result<cpal::SupportedStreamConfig, cpal::DefaultStreamConfigError>) -> String {
    match cfg {
        Ok(c) => format!(
            "{} Hz, {} canais, {:?}, buffer {:?}",
            c.sample_rate().0,
            c.channels(),
            c.sample_format(),
            c.buffer_size()
        ),
        Err(e) => format!("sem configuração padrão ({e})"),
    }
}

fn devices() -> Result<()> {
    let host = cpal::default_host();
    println!("Host de áudio: {:?}\n", host.id());
    let def_in = host.default_input_device().and_then(|d| d.name().ok());
    let def_out = host.default_output_device().and_then(|d| d.name().ok());
    println!("ENTRADAS");
    for d in host.input_devices()? {
        let n = d.name().unwrap_or_default();
        let mark = if Some(&n) == def_in.as_ref() { " (padrão)" } else { "" };
        println!("  {n}{mark}\n    {}", describe(d.default_input_config()));
    }
    println!("\nSAÍDAS");
    for d in host.output_devices()? {
        let n = d.name().unwrap_or_default();
        let mark = if Some(&n) == def_out.as_ref() { " (padrão)" } else { "" };
        println!("  {n}{mark}\n    {}", describe(d.default_output_config()));
    }
    Ok(())
}

fn find(devs: impl Iterator<Item = cpal::Device>, needle: &str) -> Option<cpal::Device> {
    let needle = needle.to_lowercase();
    devs.into_iter()
        .find(|d| d.name().map(|n| n.to_lowercase().contains(&needle)).unwrap_or(false))
}

fn check_cfg(name: &str, cfg: &cpal::SupportedStreamConfig) -> Result<()> {
    if cfg.sample_rate().0 != SR {
        bail!(
            "\"{name}\" está em {} Hz. O protótipo precisa de 48000 Hz em todos os dispositivos.\n\
             Ajuste em: Configurações > Sistema > Som > Mais configurações de som > (Reprodução ou Gravação) >\n\
             \"{name}\" > Propriedades > Avançado > 48000 Hz.",
            cfg.sample_rate().0
        );
    }
    if cfg.sample_format() != cpal::SampleFormat::F32 {
        bail!("\"{name}\" usa {:?}; o protótipo só trata F32.", cfg.sample_format());
    }
    Ok(())
}

// ---------------------------------------------------------------- processadores

trait Proc {
    fn process(&mut self, inp: &[f32], out: &mut [f32]) -> Result<()>;
}

struct Bypass;
impl Proc for Bypass {
    fn process(&mut self, inp: &[f32], out: &mut [f32]) -> Result<()> {
        out.copy_from_slice(inp);
        Ok(())
    }
}

struct Rnn {
    st: Box<nnnoiseless::DenoiseState<'static>>,
    a: Vec<f32>,
    b: Vec<f32>,
}
impl Proc for Rnn {
    fn process(&mut self, inp: &[f32], out: &mut [f32]) -> Result<()> {
        // nnnoiseless espera amostras na escala de i16
        for (a, x) in self.a.iter_mut().zip(inp) {
            *a = x * 32768.0;
        }
        self.st.process_frame(&mut self.b, &self.a);
        for (o, b) in out.iter_mut().zip(&self.b) {
            *o = b / 32768.0;
        }
        Ok(())
    }
}

struct Dfn {
    df: df::tract::DfTract,
}
impl Proc for Dfn {
    fn process(&mut self, inp: &[f32], out: &mut [f32]) -> Result<()> {
        let noisy = ndarray::ArrayView2::from_shape((1, HOP), inp)?;
        let enh = ndarray::ArrayViewMut2::from_shape((1, HOP), out)?;
        self.df.process(noisy, enh)?;
        Ok(())
    }
}

/// O modelo low latency vem no checkout git do DeepFilterNet que o cargo já baixou.
fn find_ll_model() -> Option<PathBuf> {
    let home = std::env::var_os("CARGO_HOME").map(PathBuf::from)?;
    for repo in std::fs::read_dir(home.join("git").join("checkouts")).ok()?.flatten() {
        if !repo.file_name().to_string_lossy().to_lowercase().starts_with("deepfilternet") {
            continue;
        }
        for rev in std::fs::read_dir(repo.path()).ok()?.flatten() {
            let p = rev.path().join("models").join("DeepFilterNet3_ll_onnx.tar.gz");
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

fn make_proc(mode: Mode, model: Option<PathBuf>) -> Result<(Box<dyn Proc>, String)> {
    Ok(match mode {
        Mode::Bypass => (Box::new(Bypass), "sem processamento".into()),
        Mode::Rnnoise => (
            Box::new(Rnn {
                st: nnnoiseless::DenoiseState::new(),
                a: vec![0.0; HOP],
                b: vec![0.0; HOP],
            }),
            format!("RNNoise (nnnoiseless), quadro de {} amostras", nnnoiseless::DenoiseState::FRAME_SIZE),
        ),
        Mode::Dfn | Mode::DfnLl => {
            let params = match (mode, model) {
                (_, Some(p)) => df::tract::DfParams::new(p)?,
                (Mode::DfnLl, None) => df::tract::DfParams::new(
                    find_ll_model().ok_or_else(|| anyhow!("modelo low latency não encontrado; use --modelo"))?,
                )?,
                _ => df::tract::DfParams::default(),
            };
            let df = df::tract::DfTract::new(params, &df::tract::RuntimeParams::default_with_ch(1))?;
            if df.hop_size != HOP || df.sr != SR as usize {
                bail!("DeepFilterNet com hop {} e sr {}; esperado {HOP} e {SR}", df.hop_size, df.sr);
            }
            let info = format!(
                "DeepFilterNet3{}: salto {} amostras, look-ahead {} quadros (df {}, conv {})",
                if mode == Mode::DfnLl { " low latency" } else { "" },
                df.hop_size,
                df.lookahead,
                df.df_lookahead,
                df.conv_lookahead
            );
            (Box::new(Dfn { df }), info)
        }
    })
}

/// Carrega cada processador e mede o tempo por quadro em 10 s de ruído sintético, sem dispositivo.
fn bench() -> Result<()> {
    let mut seed = 12345u32;
    let noise: Vec<f32> = (0..SR as usize * 10)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 * 0.2 - 0.1
        })
        .collect();
    for mode in [Mode::Bypass, Mode::Rnnoise, Mode::Dfn, Mode::DfnLl] {
        let t = Instant::now();
        let (mut p, info) = make_proc(mode, None)?;
        let load = t.elapsed();
        let mut out = vec![0f32; HOP];
        let mut times = Vec::new();
        for frame in noise.chunks_exact(HOP) {
            let t = Instant::now();
            p.process(frame, &mut out)?;
            times.push(t.elapsed().as_secs_f32() * 1000.0);
        }
        let (mean, _, p99, max) = stats(&times);
        println!(
            "{mode:?}: {info}\n  carregou em {:.0} ms; por quadro de 10 ms: média {mean:.2} ms, p99 {p99:.2} ms, máximo {max:.2} ms",
            load.as_secs_f32() * 1000.0
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- gravação

struct Cb {
    arrival: Instant,
    end: usize,
    n: usize,
    ts: cpal::StreamInstant,
}

struct Rec {
    x: Vec<f32>,
    cbs: Vec<Cb>,
}

impl Rec {
    fn new(cap: usize) -> Self {
        Rec { x: Vec::with_capacity(cap), cbs: Vec::with_capacity(cap / 100) }
    }
    fn push(&mut self, data: &[f32], ch: usize, arrival: Instant, ts: cpal::StreamInstant) {
        self.x.extend(data.iter().step_by(ch).copied());
        self.cbs.push(Cb { arrival, end: self.x.len(), n: data.len() / ch, ts });
    }
}

// ---------------------------------------------------------------- medição

fn run(o: Opts) -> Result<()> {
    let host = cpal::default_host();
    let mic = match &o.mic {
        Some(n) => find(host.input_devices()?, n).ok_or_else(|| anyhow!("microfone \"{n}\" não encontrado"))?,
        None => host.default_input_device().ok_or_else(|| anyhow!("sem microfone padrão"))?,
    };
    let mic_name = mic.name()?;
    if mic_name.to_lowercase().contains("cable") {
        bail!("o microfone padrão é o próprio VB-CABLE; use --mic \"nome do seu microfone\"");
    }
    let vb_missing = "VB-CABLE não encontrado. Instale em https://vb-audio.com/Cable/ e reinicie o PC.";
    let cable_in = find(host.output_devices()?, "cable input").ok_or_else(|| anyhow!(vb_missing))?;
    let cable_out = find(host.input_devices()?, "cable output").ok_or_else(|| anyhow!(vb_missing))?;

    let mic_sup = mic.default_input_config()?;
    let cin_sup = cable_in.default_output_config()?;
    let cout_sup = cable_out.default_input_config()?;
    check_cfg(&mic_name, &mic_sup)?;
    check_cfg(&cable_in.name()?, &cin_sup)?;
    check_cfg(&cable_out.name()?, &cout_sup)?;
    let (mic_cfg, cin_cfg, cout_cfg) = (mic_sup.config(), cin_sup.config(), cout_sup.config());
    let (mic_ch, cin_ch, cout_ch) =
        (mic_cfg.channels as usize, cin_cfg.channels as usize, cout_cfg.channels as usize);

    // processamento numa thread própria (o modelo é criado lá dentro)
    let in_q = Arc::new((Mutex::new(VecDeque::<f32>::with_capacity(SR as usize)), Condvar::new()));
    let out_q = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(SR as usize)));
    let stop = Arc::new(AtomicBool::new(false));
    let times = Arc::new(Mutex::new(Vec::<f32>::new()));
    let (ready_tx, ready_rx) = mpsc::channel::<Result<String>>();
    let worker = {
        let (in_q, out_q, stop, times, mode, model) =
            (in_q.clone(), out_q.clone(), stop.clone(), times.clone(), o.mode, o.model.clone());
        std::thread::spawn(move || {
            let mut p = match make_proc(mode, model) {
                Ok((p, info)) => {
                    let _ = ready_tx.send(Ok(info));
                    p
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let (mut inp, mut out) = (vec![0f32; HOP], vec![0f32; HOP]);
            loop {
                {
                    let (lock, cv) = &*in_q;
                    let mut q = lock.lock().unwrap();
                    while q.len() < HOP {
                        if stop.load(Relaxed) {
                            return;
                        }
                        q = cv.wait_timeout(q, Duration::from_millis(50)).unwrap().0;
                    }
                    for (d, s) in inp.iter_mut().zip(q.drain(..HOP)) {
                        *d = s;
                    }
                }
                let t = Instant::now();
                if let Err(e) = p.process(&inp, &mut out) {
                    eprintln!("erro no processamento: {e}");
                    out.fill(0.0);
                }
                times.lock().unwrap().push(t.elapsed().as_secs_f32() * 1000.0);
                out_q.lock().unwrap().extend(out.iter().copied());
            }
        })
    };
    println!("Carregando processamento...");
    let proc_info = ready_rx.recv()??;

    let cap = ((o.seconds + 3.0) * SR as f32) as usize;
    let ref_rec = Arc::new(Mutex::new(Rec::new(cap)));
    let cab_rec = Arc::new(Mutex::new(Rec::new(cap)));
    // só conta falhas enquanto o microfone está ligado (no fim deixamos o cabo rodar vazio de propósito)
    let mic_on = Arc::new(AtomicBool::new(true));
    let underrun_samples = Arc::new(AtomicUsize::new(0));
    let underrun_cbs = Arc::new(AtomicUsize::new(0));
    let qlens = Arc::new(Mutex::new(Vec::<usize>::with_capacity(cap / 100)));
    let out_frames = Arc::new(Mutex::new(Vec::<usize>::with_capacity(cap / 100)));
    let prefill = (o.prefill_ms / 1000.0 * SR as f32) as usize;
    let err_fn = |e: cpal::StreamError| eprintln!("erro no stream: {e}");

    let cout_stream = {
        let cab_rec = cab_rec.clone();
        cable_out.build_input_stream(
            &cout_cfg,
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                let arrival = Instant::now();
                cab_rec.lock().unwrap().push(data, cout_ch, arrival, info.timestamp().capture);
            },
            err_fn,
            None,
        )?
    };
    let cin_stream = {
        let (out_q, ur_s, ur_c, qlens, out_frames, mic_on) = (
            out_q.clone(),
            underrun_samples.clone(),
            underrun_cbs.clone(),
            qlens.clone(),
            out_frames.clone(),
            mic_on.clone(),
        );
        let mut primed = false;
        cable_in.build_output_stream(
            &cin_cfg,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                let mut q = out_q.lock().unwrap();
                out_frames.lock().unwrap().push(data.len() / cin_ch);
                if !primed {
                    if q.len() < prefill.max(1) {
                        data.fill(0.0);
                        return;
                    }
                    primed = true;
                }
                qlens.lock().unwrap().push(q.len());
                let mut missing = 0;
                for frame in data.chunks_mut(cin_ch) {
                    let s = q.pop_front().unwrap_or_else(|| {
                        missing += 1;
                        0.0
                    });
                    frame.fill(s);
                }
                if missing > 0 && mic_on.load(Relaxed) {
                    ur_s.fetch_add(missing, Relaxed);
                    ur_c.fetch_add(1, Relaxed);
                }
            },
            err_fn,
            None,
        )?
    };
    let mic_stream = {
        let (ref_rec, in_q) = (ref_rec.clone(), in_q.clone());
        mic.build_input_stream(
            &mic_cfg,
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                let arrival = Instant::now();
                ref_rec.lock().unwrap().push(data, mic_ch, arrival, info.timestamp().capture);
                let (lock, cv) = &*in_q;
                lock.lock().unwrap().extend(data.iter().step_by(mic_ch).copied());
                cv.notify_one();
            },
            err_fn,
            None,
        )?
    };

    let t0 = Instant::now();
    cout_stream.play()?;
    cin_stream.play()?;
    mic_stream.play()?;
    println!("\nMicrofone: {mic_name}\nProcessamento: {proc_info}\nPrefill: {} ms\n", o.prefill_ms);
    println!(">>> FALE SEM PARAR agora (por exemplo, conte em voz alta de 1 a 30) <<<");
    let total = o.seconds.ceil() as u64;
    for s in (1..=total).rev() {
        print!("\r  gravando... restam {s:>2} s ");
        use std::io::Write;
        std::io::stdout().flush().ok();
        std::thread::sleep(Duration::from_secs(1));
    }
    println!("\r  pronto, pode parar de falar.        ");
    drop(mic_stream);
    mic_on.store(false, Relaxed);
    std::thread::sleep(Duration::from_millis(800)); // deixa o fim passar pelo cabo
    drop(cin_stream);
    drop(cout_stream);
    stop.store(true, Relaxed);
    worker.join().ok();

    let ref_rec = std::mem::replace(&mut *ref_rec.lock().unwrap(), Rec::new(0));
    let cab_rec = std::mem::replace(&mut *cab_rec.lock().unwrap(), Rec::new(0));
    let times = times.lock().unwrap().clone();
    let qlens = qlens.lock().unwrap().clone();
    let out_frames = out_frames.lock().unwrap().clone();

    let report = analyze(
        &o,
        &mic_name,
        &proc_info,
        t0,
        &ref_rec,
        &cab_rec,
        &times,
        &qlens,
        &out_frames,
        underrun_samples.load(Relaxed),
        underrun_cbs.load(Relaxed),
    );
    println!("\n{report}");

    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let dir = o.out_dir.join(format!("{:?}-{secs}", o.mode).to_lowercase());
    std::fs::create_dir_all(&dir)?;
    write_wav(&dir.join("microfone.wav"), &ref_rec.x)?;
    write_wav(&dir.join("cable.wav"), &cab_rec.x)?;
    std::fs::write(dir.join("resumo.txt"), &report)?;
    println!("Gravações e resumo em: {}", dir.display());
    Ok(())
}

fn write_wav(path: &std::path::Path, x: &[f32]) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SR,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec)?;
    for &s in x {
        w.write_sample(s)?;
    }
    w.finalize()?;
    Ok(())
}

// ---------------------------------------------------------------- análise

/// Momento (s desde t0) em que a amostra 0 "teria chegado", usando o bloco que chegou mais cedo
/// em relação ao esperado (menos atraso de agendamento).
fn anchor_arrival(r: &Rec, t0: Instant) -> Option<f64> {
    r.cbs
        .iter()
        .skip(SKIP_CBS)
        .map(|c| c.arrival.duration_since(t0).as_secs_f64() - c.end as f64 / SR as f64)
        .min_by(|a, b| a.total_cmp(b))
}

fn ts_rel(ts: cpal::StreamInstant, base: cpal::StreamInstant) -> f64 {
    if ts >= base {
        ts.duration_since(&base).unwrap().as_secs_f64()
    } else {
        -base.duration_since(&ts).unwrap().as_secs_f64()
    }
}

/// Momento (s desde `base`) da amostra 0 pelo carimbo de captura do WASAPI (mediana).
fn anchor_ts(r: &Rec, base: cpal::StreamInstant) -> Option<f64> {
    let mut v: Vec<f64> = r
        .cbs
        .iter()
        .skip(SKIP_CBS)
        .map(|c| ts_rel(c.ts, base) - (c.end - c.n) as f64 / SR as f64)
        .collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    Some(v[v.len() / 2])
}

/// Envelope em 1 kHz numa linha do tempo absoluta (índice = ms desde `origin`).
fn envelope(x: &[f32], anchor: f64, origin: f64, len_ms: usize) -> Vec<f32> {
    let mut sum = vec![0f32; len_ms];
    let mut cnt = vec![0u32; len_ms];
    for (j, s) in x.iter().enumerate() {
        let t = anchor + j as f64 / SR as f64 - origin;
        let m = (t * 1000.0).floor();
        if m >= 0.0 && (m as usize) < len_ms {
            sum[m as usize] += s.abs();
            cnt[m as usize] += 1;
        }
    }
    sum.iter().zip(&cnt).map(|(s, &c)| if c > 0 { s / c as f32 } else { f32::NAN }).collect()
}

fn pearson(pairs: impl Iterator<Item = (f32, f32)>) -> f32 {
    let (mut n, mut sa, mut sb, mut saa, mut sbb, mut sab) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
    for (a, b) in pairs {
        if a.is_nan() || b.is_nan() {
            continue;
        }
        let (a, b) = (a as f64, b as f64);
        n += 1.0;
        sa += a;
        sb += b;
        saa += a * a;
        sbb += b * b;
        sab += a * b;
    }
    if n < 10.0 {
        return 0.0;
    }
    let cov = sab / n - sa / n * sb / n;
    let va = saa / n - (sa / n).powi(2);
    let vb = sbb / n - (sb / n).powi(2);
    if va <= 0.0 || vb <= 0.0 {
        return 0.0;
    }
    (cov / (va * vb).sqrt()) as f32
}

fn stats(v: &[f32]) -> (f32, f32, f32, f32) {
    if v.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let mean = s.iter().sum::<f32>() / s.len() as f32;
    let p = |q: f32| s[((s.len() - 1) as f32 * q) as usize];
    (mean, p(0.5), p(0.99), *s.last().unwrap())
}

fn median_usize(v: &[usize]) -> usize {
    if v.is_empty() {
        return 0;
    }
    let mut s = v.to_vec();
    s.sort();
    s[s.len() / 2]
}

#[allow(clippy::too_many_arguments)]
fn analyze(
    o: &Opts,
    mic_name: &str,
    proc_info: &str,
    t0: Instant,
    r: &Rec,
    c: &Rec,
    times: &[f32],
    qlens: &[usize],
    out_frames: &[usize],
    ur_samples: usize,
    ur_cbs: usize,
) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "=== RESULTADO ({:?}) ===", o.mode);
    let _ = writeln!(s, "Microfone: {mic_name}");
    let _ = writeln!(s, "Processamento: {proc_info}");
    let _ = writeln!(s, "Prefill da saída: {} ms", o.prefill_ms);
    let _ = writeln!(
        s,
        "Tamanho típico dos blocos: microfone {} amostras, CABLE Input {}, CABLE Output {}",
        median_usize(&r.cbs.iter().map(|c| c.n).collect::<Vec<_>>()),
        median_usize(out_frames),
        median_usize(&c.cbs.iter().map(|c| c.n).collect::<Vec<_>>()),
    );

    let rms = (r.x.iter().map(|x| x * x).sum::<f32>() / r.x.len().max(1) as f32).sqrt();
    if rms < 1e-3 {
        let _ = writeln!(s, "AVISO: o microfone gravou quase silêncio (RMS {rms:.5}); fale mais alto ou confira o microfone.");
    }

    let (Some(ar), Some(ac)) = (anchor_arrival(r, t0), anchor_arrival(c, t0)) else {
        let _ = writeln!(s, "Gravação curta demais para medir.");
        return s;
    };

    // busca grossa pelo envelope (1 ms de resolução), atraso de -20 a 600 ms
    let origin = ar.min(ac);
    let len_ms = ((r.x.len().max(c.x.len()) as f64 / SR as f64 + (ar - ac).abs()) * 1000.0) as usize + 1000;
    let er = envelope(&r.x, ar, origin, len_ms);
    let ec = envelope(&c.x, ac, origin, len_ms);
    let (mut best_ms, mut best_r) = (0i64, f32::MIN);
    for tau in -20i64..=600 {
        let rr = pearson((0..len_ms).filter_map(|m| {
            let k = m as i64 + tau;
            (k >= 0 && (k as usize) < len_ms).then(|| (er[m], ec[k as usize]))
        }));
        if rr > best_r {
            best_r = rr;
            best_ms = tau;
        }
    }

    // refinamento amostra a amostra (±3 ms) no trecho de 4 s mais forte do microfone
    let win = (4 * SR) as usize;
    let step = SR as usize / 2;
    let start = (0..r.x.len().saturating_sub(win))
        .step_by(step)
        .max_by(|&a, &b| {
            let e = |i: usize| r.x[i..i + win].iter().map(|x| x * x).sum::<f32>();
            e(a).total_cmp(&e(b))
        })
        .unwrap_or(0);
    let end = (start + win).min(r.x.len());
    let coarse = best_ms as f64 / 1000.0;
    let (mut fine, mut fine_r) = (coarse, f32::MIN);
    for i in -144i64..=144 {
        let tau = coarse + i as f64 / SR as f64;
        let rr = pearson((start..end).filter_map(|j| {
            let k = ((ar + j as f64 / SR as f64 + tau - ac) * SR as f64).round() as i64;
            (k >= 0 && (k as usize) < c.x.len()).then(|| (r.x[j], c.x[k as usize]))
        }));
        if rr > fine_r {
            fine_r = rr;
            fine = tau;
        }
    }
    let lat = if fine_r >= 0.3 { fine } else { coarse };

    let _ = writeln!(s, "\nLATÊNCIA ACRESCENTADA (microfone direto -> saída do VB-CABLE)");
    let _ = writeln!(
        s,
        "  pela chegada dos blocos:  {:.1} ms   (envelope {:.1} ms, correlação {:.2}; forma de onda correlação {:.2})",
        lat * 1000.0,
        coarse * 1000.0,
        best_r,
        fine_r
    );
    if let (Some(base), true) = (r.cbs.first().map(|c| c.ts), fine_r >= 0.3 || best_r >= 0.3) {
        if let (Some(tr), Some(tc)) = (anchor_ts(r, base), anchor_ts(c, base)) {
            let lat_ts = lat - (ac - ar) + (tc - tr);
            let _ = writeln!(s, "  pelo carimbo do WASAPI:   {:.1} ms", lat_ts * 1000.0);
        }
    }
    if best_r < 0.3 {
        let _ = writeln!(s, "  AVISO: correlação baixa; a medição não é confiável. Repita falando mais alto e sem pausas.");
    }

    let (mean, p50, p99, max) = stats(times);
    let _ = writeln!(s, "\nTEMPO DE PROCESSAMENTO POR QUADRO DE 10 ms ({} quadros)", times.len());
    let _ = writeln!(
        s,
        "  média {mean:.2} ms, mediana {p50:.2} ms, p99 {p99:.2} ms, máximo {max:.2} ms  (carga média de um núcleo: {:.0}%)",
        mean / 10.0 * 100.0
    );
    let qms: Vec<f32> = qlens.iter().map(|&q| q as f32 / SR as f32 * 1000.0).collect();
    let (qmean, _, _, qmax) = stats(&qms);
    let qmin = qms.iter().copied().fold(f32::INFINITY, f32::min);
    let _ = writeln!(
        s,
        "\nFILA ANTES DO VB-CABLE: mínimo {qmin:.1} ms, média {qmean:.1} ms, máximo {qmax:.1} ms"
    );
    let _ = writeln!(
        s,
        "FALHAS (faltou áudio para o VB-CABLE): {ur_cbs} blocos, {:.1} ms no total{}",
        ur_samples as f32 / SR as f32 * 1000.0,
        if ur_cbs > 0 { "  <- estalos audíveis; tente --prefill-ms maior" } else { "" }
    );
    s
}
