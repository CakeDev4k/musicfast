//! Os bytes de uma música e o decodificador sobre eles.
//!
//! **A música inteira vai para a memória antes de tocar.** Medido em
//! 28/10/2026: 3,4 MB (3:34 em AAC 128 kbps) descem em 0,18 s com a conexão
//! aberta, e o Symphonia decodifica a música toda em ~140 ms. Contra os ~3 s
//! da resolução, esperar o download é invisível, e em troca o decodificador
//! lê de um `Cursor` que nunca bloqueia: pode rodar no callback de áudio, a
//! busca de posição é instantânea e não há fila de PCM para esvaziar.
//! Custo: ~1 MB por minuto de música em RAM, para a atual e a próxima.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase};

use crate::ytdlp::Resolved;

/// Abaixo de 10 MB o YouTube entrega cada pedaço sem limitar a velocidade
/// (o mesmo que o yt-dlp faz com `http_chunk_size`).
const CHUNK: u64 = 8 * 1024 * 1024;
/// Um episódio de podcast de 4 h em 128 kbps tem ~230 MB.
pub(crate) const MAX_BYTES: usize = 300 * 1024 * 1024;

pub fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        // O endereço é do IP que o yt-dlp usou (`--force-ipv4`).
        .local_address(Some(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)))
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(90))
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .expect("cliente HTTP")
}

/// O cliente para um endereço pedido por IPv6 (`Resolved::ipv6`): o de
/// `http_client` sai só por IPv4. Criado na primeira vez que precisa.
fn ipv6_client() -> &'static reqwest::blocking::Client {
    static CLIENT: std::sync::OnceLock<reqwest::blocking::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .local_address(Some(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)))
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(90))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .expect("cliente HTTP")
    })
}

pub enum FetchError {
    /// 403/410: o endereço venceu ou é de outro IP. Resolver de novo.
    Expired,
    Other(String),
}

/// Os bytes de uma música, divididos entre o cache do player e o
/// decodificador sem cópia. `Arc<Vec<u8>>` e não `Arc<[u8]>`: converter o
/// `Vec` baixado em `Arc<[u8]>` copiava a música inteira e dobrava o pico de
/// memória do download (60 MB a mais num mix de 1 h).
#[derive(Clone)]
pub struct Audio(Arc<Vec<u8>>);

impl Audio {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// Os bytes, sem cópia quando ninguém mais os segura.
    pub(crate) fn into_vec(self) -> Vec<u8> {
        Arc::try_unwrap(self.0).unwrap_or_else(|shared| (*shared).clone())
    }
}

impl From<Vec<u8>> for Audio {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Arc::new(bytes))
    }
}

impl AsRef<[u8]> for Audio {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// O começo que basta para a música já tocar enquanto o resto desce: ~30 s a
/// 128 kbps (o arquivo vem em fragmentos de 10 s e ~160 kB; um cortado no
/// meio não toca, então são três). Cabe no primeiro 1 MB, que o YouTube entrega mesmo às sessões
/// que ele limita (`direct`).
pub const HEAD: usize = 512 * 1024;
/// Se o resto chega antes disto, esperar por ele é mais simples que emendar.
const HEAD_WORTH: Duration = Duration::from_millis(300);
/// Recebe o começo da música e quantos segundos ele tem.
pub type Head = Box<dyn FnOnce(Audio, f64) + Send>;

pub fn fetch(http: &reqwest::blocking::Client, r: &Resolved) -> Result<Audio, FetchError> {
    fetch_with(http, r, &mut |_, _| {}, None)
}

/// Como `fetch`, contando o que já desceu (o feito e o total, em bytes ou,
/// pelo HLS, em pedaços) a cada pedaço: o download para ouvir sem internet mostra o progresso.
/// `head` recebe o começo antes, quando o resto ainda demora.
pub fn fetch_with(http: &reqwest::blocking::Client, r: &Resolved, progress: &mut dyn FnMut(u64, Option<u64>), mut head: Option<Head>) -> Result<Audio, FetchError> {
    let started = std::time::Instant::now();
    let http = if r.ipv6() { ipv6_client() } else { http };
    // O endereço do cliente de TV leva 403 até o `available_at` (o yt-dlp
    // dorme o mesmo tempo antes de baixar). Teto de 10 s: além disso, a
    // espera é o defeito, e o 403 manda resolver de novo.
    if let Some(at) = r.available_at {
        let now = crate::ytdlp::now();
        if at > now {
            std::thread::sleep(Duration::from_secs((at - now).min(10)));
        }
    }
    let mut data: Vec<u8> = Vec::with_capacity(r.size.unwrap_or(4 << 20).min(MAX_BYTES as u64) as usize);
    loop {
        let start = data.len() as u64;
        let end = match r.size {
            Some(total) if start >= total => break,
            Some(total) => (start + CHUNK - 1).min(total - 1),
            None => start + CHUNK - 1,
        };
        let mut req = http.get(format!("{}&range={start}-{end}", r.url));
        if let Some(ua) = &r.user_agent {
            req = req.header("User-Agent", ua);
        }
        let t = musicfast_i18n::t();
        let resp = req.send().map_err(|e| FetchError::Other(t.download_failed(&e.to_string())))?;
        match resp.status().as_u16() {
            200 | 206 => {}
            // A sessão pode estar entre as que só recebem o começo do
            // arquivo: o HLS do mesmo pedido tem a música inteira.
            403 | 410 => {
                return match &r.hls {
                    Some(master) => {
                        if let Some(head) = head.take().filter(|_| start == 0) {
                            spawn_head(http.clone(), r, head);
                        }
                        crate::direct::fetch_hls(http, r, master, progress)
                    }
                    None => Err(FetchError::Expired),
                };
            }
            s => return Err(FetchError::Other(t.audio_server_answered(s))),
        }
        let before = data.len();
        let body_started = std::time::Instant::now();
        // Em pedaços de 256 kB, para o progresso andar dentro do pedido.
        let mut body = resp.take(CHUNK + 1);
        loop {
            let read = (&mut body)
                .take(256 * 1024)
                .read_to_end(&mut data)
                .map_err(|e| FetchError::Other(t.download_interrupted(&e.to_string())))?;
            if read == 0 {
                break;
            }
            progress(data.len() as u64, r.size);
            if data.len() >= HEAD && let Some(head) = head.take() {
                let left = r.size.unwrap_or(0).saturating_sub(data.len() as u64) as f64;
                let wait = body_started.elapsed().as_secs_f64() * left / (data.len() - before) as f64;
                if start == 0 && wait > HEAD_WORTH.as_secs_f64() && let Ok((_, secs)) = crate::m4a::head(data.clone()) {
                    head(Audio::from(data.clone()), secs);
                }
            }
        }
        let got = (data.len() - before) as u64;
        if data.len() > MAX_BYTES {
            return Err(FetchError::Other(t.audio_too_long.into()));
        }
        if got == 0 || (r.size.is_none() && got < CHUNK) {
            break;
        }
    }
    if data.is_empty() {
        return Err(FetchError::Other(musicfast_i18n::t().audio_empty.into()));
    }
    log::info!("{}: {} kB em {} ms", r.video_id, data.len() / 1024, started.elapsed().as_millis());
    // Sem o tamanho de antemão, o `Vec` cresceu dobrando: a sobra sai.
    if data.capacity() > data.len() + data.len() / 8 {
        data.shrink_to_fit();
    }
    Ok(Audio(Arc::new(data)))
}

/// O começo do arquivo, pedido à parte, numa sessão em que o arquivo inteiro
/// é negado: toca em ~30 ms, enquanto o HLS vem em ~400.
fn spawn_head(http: reqwest::blocking::Client, r: &Resolved, head: Head) {
    let mut req = http.get(format!("{}&range=0-{}", r.url, HEAD - 1)).timeout(Duration::from_secs(8));
    if let Some(ua) = &r.user_agent {
        req = req.header("User-Agent", ua);
    }
    let _ = std::thread::Builder::new().name("comeco".into()).spawn(move || {
        let bytes = req.send().and_then(|resp| resp.error_for_status()).and_then(|resp| resp.bytes());
        // Sem ele, a música só espera o resto, como antes.
        if let Ok((bytes, secs)) = bytes.map_err(|e| e.to_string()).and_then(|b| crate::m4a::head(b.to_vec())) {
            head(Audio::from(bytes), secs);
        }
    });
}

pub struct Decoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    pub rate: u32,
    pub duration: Option<f64>,
    /// Quadros a descartar depois de uma busca exata.
    skip: u64,
    /// Pacotes até este instante já foram tocados (`take_over`).
    past: Option<i64>,
    packet: Vec<f32>,
    channels: usize,
}

impl Decoder {
    pub fn open(bytes: Audio) -> Result<Self, String> {
        let t = musicfast_i18n::t();
        let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(bytes)), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        hint.with_extension("m4a");
        let format = symphonia::default::get_probe()
            .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| t.audio_format_unknown(&e.to_string()))?;
        let track = format
            .default_track(TrackType::Audio)
            .ok_or(t.audio_no_track)?;
        let track_id = track.id;
        let time_base = track.time_base;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or(t.audio_no_params)?
            .clone();
        let rate = params.sample_rate.ok_or(t.audio_no_rate)?;
        let duration = match (track.num_frames, time_base) {
            (Some(frames), Some(tb)) => tb
                .calc_time(symphonia::core::units::Timestamp::new(frames as i64))
                .map(|t| t.as_secs_f64()),
            (Some(frames), None) => Some(frames as f64 / rate as f64),
            _ => None,
        };
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| t.audio_no_decoder(&e.to_string()))?;
        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            rate,
            duration,
            skip: 0,
            past: None,
            packet: Vec::with_capacity(8192),
            channels: 2,
        })
    }

    /// Decodifica o próximo pacote e acrescenta a `out` em estéreo
    /// intercalado. `Ok(false)` no fim da música.
    pub fn decode_into(&mut self, out: &mut Vec<f32>) -> Result<bool, &'static str> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(false),
                Err(SymphoniaError::IoError(_)) => return Ok(false),
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => return Err(musicfast_i18n::t().audio_corrupted),
            };
            if packet.track_id != self.track_id || self.past.is_some_and(|past| packet.pts.get() <= past) {
                continue;
            }
            self.past = Some(packet.pts.get());
            let decoded = match self.decoder.decode(&packet) {
                Ok(d) => d,
                // Um pacote ruim vira um silêncio de 23 ms, não o fim da música.
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(_) => return Err(musicfast_i18n::t().audio_decoder_failed),
            };
            self.channels = decoded.spec().channels().count().max(1);
            decoded.copy_to_vec_interleaved(&mut self.packet);
            let ch = self.channels;
            let frames = self.packet.len() / ch;
            let first = (self.skip as usize).min(frames);
            self.skip -= first as u64;
            out.reserve((frames - first) * 2);
            for f in first..frames {
                let l = self.packet[f * ch];
                let r = if ch > 1 { self.packet[f * ch + 1] } else { l };
                out.push(l);
                out.push(r);
            }
            return Ok(true);
        }
    }

    /// Segue pelo arquivo inteiro (`full`) de onde este, só com o começo da
    /// mesma música, parou: o AAC continua com o mesmo decodificador, então a
    /// emenda sai amostra por amostra igual. `false` se não dá (nada mudou).
    pub fn take_over(&mut self, full: &mut Self) -> bool {
        if full.rate != self.rate || full.time_base != self.time_base {
            return false;
        }
        if let Some(past) = self.past {
            let ts = symphonia::core::units::Timestamp::new(past.max(0));
            match full.format.seek(SeekMode::Accurate, SeekTo::Timestamp { ts, track_id: full.track_id }) {
                Ok(seeked) if seeked.actual_ts.get() <= past.max(0) => {}
                _ => return false,
            }
        }
        std::mem::swap(&mut self.format, &mut full.format);
        std::mem::swap(&mut self.track_id, &mut full.track_id);
        true
    }

    /// Vai para `secs`; devolve onde ficou.
    pub fn seek(&mut self, secs: f64) -> f64 {
        let Some(time) = Time::try_from_secs_f64(secs.max(0.0)) else { return 0.0 };
        match self.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track_id) }) {
            Ok(seeked) => {
                self.decoder.reset();
                self.past = Some(seeked.actual_ts.get() - 1);
                let delta = seeked.required_ts.get() - seeked.actual_ts.get();
                // O contêiner volta ao começo do pacote; o resto até o ponto
                // pedido é descartado na decodificação.
                self.skip = match self.time_base {
                    Some(tb) => tb
                        .calc_time(symphonia::core::units::Timestamp::new(delta.max(0)))
                        .map(|t| (t.as_secs_f64() * self.rate as f64) as u64)
                        .unwrap_or(0),
                    None => delta.max(0) as u64,
                };
                secs.max(0.0)
            }
            Err(_) => 0.0,
        }
    }
}

/// Interpolação linear entre taxas, só para quando a placa recusa 44,1 kHz
/// (o WASAPI aceita com `AUTOCONVERTPCM`, que o cpal liga; aqui é reserva).
#[derive(Clone, Debug)]
pub struct Resampler {
    step: f64,
    t: f64,
    prev: [f32; 2],
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self { step: from as f64 / to as f64, t: 1.0, prev: [0.0; 2] }
    }

    pub fn is_passthrough(&self) -> bool {
        (self.step - 1.0).abs() < 1e-9
    }

    /// `input` em estéreo intercalado na taxa de origem; `out` recebe na de
    /// destino. A posição continua entre chamadas.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let n = input.len() / 2;
        if n == 0 {
            return;
        }
        // O fluxo virtual é `prev, input[0], input[1]...`: o índice 0 é o
        // último quadro da chamada anterior.
        let at = |i: usize, c: usize, prev: &[f32; 2]| if i == 0 { prev[c] } else { input[(i - 1) * 2 + c] };
        while self.t < n as f64 {
            let i = self.t.floor() as usize;
            let frac = (self.t - i as f64) as f32;
            for c in 0..2 {
                let a = at(i, c, &self.prev);
                let b = at(i + 1, c, &self.prev);
                out.push(a + (b - a) * frac);
            }
            self.t += self.step;
        }
        self.t -= n as f64;
        self.prev = [input[(n - 1) * 2], input[(n - 1) * 2 + 1]];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_keeps_the_length_ratio_and_a_constant_signal() {
        let mut r = Resampler::new(44_100, 48_000);
        let input = vec![0.5f32; 44_100 * 2];
        let mut out = Vec::new();
        for chunk in input.chunks(2048) {
            r.process(chunk, &mut out);
        }
        let frames = out.len() / 2;
        assert!((frames as i64 - 48_000).abs() <= 2, "{frames}");
        // Depois do primeiro quadro (que interpola do silêncio inicial).
        assert!(out[4..].iter().all(|s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn same_rate_is_passthrough() {
        assert!(Resampler::new(44_100, 44_100).is_passthrough());
    }

    /// O som inteiro de um decodificador.
    fn pcm(d: &mut Decoder) -> Vec<f32> {
        let mut out = Vec::new();
        while d.decode_into(&mut out).expect("decodificar") {}
        out
    }

    /// A emenda do começo com o arquivo inteiro sai amostra por amostra igual
    /// a tocar o arquivo inteiro desde o início, pelos dois caminhos (o
    /// arquivo e o HLS), a partir do começo e depois de uma busca.
    /// Contra o YouTube: `cargo test -p musicfast-player -- --ignored emenda_live`.
    #[test]
    #[ignore]
    fn emenda_live() {
        let http = http_client();
        let direct = crate::direct::Direct::new(http.clone(), Arc::new(musicfast_ytm::Client::new("pt", "BR").unwrap()));
        let r = direct.resolve("djV11Xbc914").expect("resolver");
        let agent = r.user_agent.clone().unwrap();
        let raw = http.get(format!("{}&range=0-{}", r.url, HEAD - 1)).header("User-Agent", agent).send().unwrap().error_for_status().unwrap().bytes().unwrap().to_vec();
        let (remuxed, secs) = crate::m4a::head(raw.clone()).unwrap();
        assert!((25.0..35.0).contains(&secs), "{secs}");
        let master = r.hls.clone().expect("sem HLS");
        let Ok(hls) = crate::direct::fetch_hls(&http, &r, &master, &mut |_, _| {}) else { panic!("HLS") };
        let mut cases = vec![("hls", remuxed, hls)];
        // Numa sessão limitada o arquivo inteiro não vem; aí só o HLS é conferido.
        let file = http.get(format!("{}&range=0-{}", r.url, r.size.unwrap() - 1)).header("User-Agent", r.user_agent.clone().unwrap()).send().unwrap();
        if file.status().is_success() {
            cases.push(("arquivo", raw, file.bytes().unwrap().to_vec().into()));
        }
        for (name, head, full) in cases {
            for at in [0.0, 7.3] {
                let mut whole = Decoder::open(full.clone()).unwrap();
                let mut first = Decoder::open(head.clone().into()).unwrap();
                if at > 0.0 {
                    whole.seek(at);
                    first.seek(at);
                }
                let expected = pcm(&mut whole);
                // Emendado no meio do começo, e só no fim dele.
                for packets in [50, usize::MAX] {
                    let mut d = Decoder::open(head.clone().into()).unwrap();
                    if at > 0.0 {
                        d.seek(at);
                    }
                    let mut got = Vec::new();
                    let mut n = 0;
                    while n < packets && d.decode_into(&mut got).unwrap() {
                        n += 1;
                    }
                    let cut = got.len();
                    assert!(d.take_over(&mut Decoder::open(full.clone()).unwrap()), "{name}: não emendou");
                    while d.decode_into(&mut got).unwrap() {}
                    let different = got.iter().zip(&expected).position(|(a, b)| a != b);
                    println!("{name} a partir de {at}: emenda em {:.2} s, {} amostras (esperadas {}), diferença em {different:?}", cut as f64 / 2.0 / d.rate as f64, got.len(), expected.len());
                    assert!(got.len() == expected.len() && different.is_none(), "{name}");
                }
            }
        }
    }
}
