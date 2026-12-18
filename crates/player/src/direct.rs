//! O áudio direto do YouTube, sem abrir o yt-dlp.
//!
//! **Por quê (medido em 18/12/2026, nesta máquina).** Das ~2,5 s que o yt-dlp
//! leva numa música nova, 0,7 s são abrir o programa e quase todo o resto é
//! baixar a página do vídeo; o pedido que traz o endereço do áudio (`player`,
//! cliente `visionos`) leva 0,1–0,2 s. Feito daqui, pela conexão já aberta, a
//! música inteira chega em 0,8–0,95 s, do clique ao último byte.
//!
//! **O arquivo primeiro, o HLS quando ele é negado.** O YouTube pôs parte das
//! sessões num teste em que o arquivo (formato 140) só entrega o primeiro
//! 1 MB e responde 403 ao resto. O yt-dlp abre uma sessão nova por música, e
//! quando caía numa dessas a música pagava a resolução inteira de novo (ou
//! era pulada, no segundo 403). A mesma resposta do `player` traz a lista
//! HLS (formato 234), que entrega a música inteira também nessas sessões, e
//! os quadros AAC são byte a byte os do 140. Os pedaços vêm em ADTS
//! (`.aac`); `m4a::from_adts` os põe num MP4, sem recodificar, então o
//! cache, os downloads e o arrastar para o Premiere não mudam.
//!
//! Não resolve desafio nem forja prova de navegador: quando o YouTube nega,
//! o erro volta e o `ytdlp::resolve` segue com os jeitos do yt-dlp.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use musicfast_ytm::Client;
use serde_json::{Value, json};

use crate::source::{Audio, FetchError, MAX_BYTES};
use crate::ytdlp::{Resolved, now};

/// O `visionos` como o yt-dlp o descreve (lido do tráfego dele em
/// 18/12/2026). Se o YouTube o recusar, `strategy` o põe de lado sozinho.
const CLIENT_ID: &str = "101";
const CLIENT_VERSION: &str = "1.02";
const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
/// AAC de 128 kbps, o mesmo áudio do formato 140.
const ITAG: &str = "234";
/// Um pedido pequeno (player, listas) que passa disto está preso: o yt-dlp
/// assume.
const REQUEST_LIMIT: Duration = Duration::from_secs(8);
/// Pedaços (~6 s de música, ~100 kB) pedidos ao mesmo tempo. Numa conexão
/// por trabalhador, reaproveitada: 45 a 64 pedaços em 0,13–0,34 s.
const WORKERS: usize = 8;

#[derive(Clone)]
pub struct Direct {
    /// O mesmo cliente dos downloads: sai por IPv4, e o endereço só vale
    /// para o IP que o pediu.
    http: reqwest::blocking::Client,
    /// De quem vem o `visitorData` (sem ele o YouTube nega o pedido).
    client: Arc<Client>,
}

impl Direct {
    pub fn new(http: reqwest::blocking::Client, client: Arc<Client>) -> Self {
        Self { http, client }
    }

    /// Os endereços (arquivo e HLS) de uma música. O erro já vem
    /// explicado, nas palavras que o `ytdlp::kind` conhece.
    pub fn resolve(&self, video_id: &str) -> Result<Resolved, String> {
        let started = Instant::now();
        let visitor = match self.client.visitor() {
            Some(v) => v,
            None => self.client.fetch_visitor().map_err(|e| format!("o YouTube não deu o visitante: {e}"))?,
        };
        let body = json!({
            "context": { "client": {
                "clientName": "VISIONOS", "clientVersion": CLIENT_VERSION,
                "deviceMake": "Apple", "deviceModel": "RealityDevice17,1", "userAgent": USER_AGENT,
                "osName": "visionOS", "osVersion": "26.5.23O471",
                "hl": "en", "timeZone": "UTC", "utcOffsetMinutes": 0,
            }},
            "videoId": video_id,
            "playbackContext": { "contentPlaybackContext": { "html5Preference": "HTML5_PREF_WANTS" } },
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        let answer: Value = self
            .http
            .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
            .timeout(REQUEST_LIMIT)
            .header("User-Agent", USER_AGENT)
            .header("Origin", "https://www.youtube.com")
            .header("X-Youtube-Client-Name", CLIENT_ID)
            .header("X-Youtube-Client-Version", CLIENT_VERSION)
            .header("X-Goog-Visitor-Id", visitor)
            .json(&body)
            .send()
            .map_err(|e| offline(&e))?
            .error_for_status()
            .map_err(|e| refused(e.status()))?
            .json()
            .map_err(|e| format!("resposta do player ilegível: {e}"))?;
        let mut resolved = read_player(video_id, &answer)?;
        resolved.user_agent = Some(USER_AGENT.to_owned());
        log::info!("resolvido {video_id} (direto) em {} ms", started.elapsed().as_millis());
        Ok(resolved)
    }
}

fn offline(e: &reqwest::Error) -> String {
    // "sem conexão" diz ao `ytdlp::kind` que os outros jeitos dariam no
    // mesmo; um pedido que só demorou é defeito deste.
    if e.is_timeout() { "o pedido direto demorou demais".into() } else { format!("sem conexão com o YouTube ({e})") }
}

fn refused(status: Option<reqwest::StatusCode>) -> String {
    format!("o YouTube recusou o pedido direto ({})", status.map_or(403, |s| s.as_u16()))
}

/// Os endereços na resposta do `player`, ou por que não há nenhum.
fn read_player(video_id: &str, answer: &Value) -> Result<Resolved, String> {
    let status = answer["playabilityStatus"]["status"].as_str().unwrap_or_default();
    let reason = answer["playabilityStatus"]["reason"].as_str().unwrap_or_default();
    if status != "OK" {
        return Err(crate::ytdlp::explain(&format!("ERROR: {}", if reason.is_empty() { status } else { reason })));
    }
    let data = &answer["streamingData"];
    // Um vídeo dublado repete o 140 por idioma; o original é o padrão.
    let files = || data["adaptiveFormats"].as_array().into_iter().flatten().filter(|f| f["itag"] == 140 && f["url"].is_string());
    let file = files().find(|f| f["audioTrack"]["audioIsDefault"] != false).or_else(|| files().next());
    let url = file.and_then(|f| f["url"].as_str()).ok_or("o YouTube não ofereceu o áudio direto")?;
    let seconds = |v: &Value| v.as_str().and_then(|s| s.parse::<u64>().ok());
    Ok(Resolved {
        video_id: video_id.to_owned(),
        url: url.to_owned(),
        size: file.and_then(|f| seconds(&f["contentLength"])),
        duration: seconds(&answer["videoDetails"]["lengthSeconds"]).map(|s| s as f64),
        user_agent: None,
        expires_at: crate::ytdlp::expiry(url).unwrap_or_else(|| now() + 3600),
        available_at: None,
        format_id: Some("140".to_owned()),
        hls: data["hlsManifestUrl"].as_str().map(str::to_owned),
        way: None,
        resolved_at: 0,
    })
}

/// A lista de pedaços do áudio de 128 kbps, na lista principal. Um vídeo
/// dublado tem uma por idioma: a marcada `DEFAULT=YES` é a original.
fn audio_playlist(master: &str) -> Option<&str> {
    let group = format!("GROUP-ID=\"{ITAG}\"");
    let mut all = master.lines().filter(|l| l.starts_with("#EXT-X-MEDIA:") && l.contains("TYPE=AUDIO") && l.contains(&group));
    let first = all.clone().next()?;
    let line = all.find(|l| l.contains("DEFAULT=YES")).unwrap_or(first);
    let uri = line.split_once("URI=\"")?.1;
    uri.split('"').next().filter(|u| u.starts_with("https://"))
}

fn get(http: &reqwest::blocking::Client, url: &str, agent: Option<&str>, limit: Duration) -> Result<Vec<u8>, FetchError> {
    let t = musicfast_i18n::t();
    let mut req = http.get(url).timeout(limit);
    if let Some(agent) = agent {
        req = req.header("User-Agent", agent);
    }
    let resp = req.send().map_err(|e| FetchError::Other(t.download_failed(&e.to_string())))?;
    match resp.status().as_u16() {
        200 | 206 => resp.bytes().map(|b| b.to_vec()).map_err(|e| FetchError::Other(t.download_interrupted(&e.to_string()))),
        403 | 410 => Err(FetchError::Expired),
        s => Err(FetchError::Other(t.audio_server_answered(s))),
    }
}

/// Os endereços dos pedaços. `None` se a lista não está completa (uma
/// transmissão ao vivo não tem fim) ou não é uma lista.
fn segments(playlist: &str) -> Option<Vec<&str>> {
    let complete = playlist.starts_with("#EXTM3U") && playlist.contains("#EXT-X-ENDLIST");
    let urls: Vec<&str> = playlist.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    (complete && !urls.is_empty() && urls.iter().all(|u| u.starts_with("https://"))).then_some(urls)
}

/// Baixa todos os pedaços, vários por vez, e devolve o `.m4a` da música.
/// `progress` recebe pedaços prontos e o total.
pub fn fetch_hls(http: &reqwest::blocking::Client, r: &Resolved, master: &str, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<Audio, FetchError> {
    let started = Instant::now();
    let t = musicfast_i18n::t();
    let agent = r.user_agent.as_deref();
    let text = |url: &str| get(http, url, agent, REQUEST_LIMIT).map(|b| String::from_utf8_lossy(&b).into_owned());
    let master = text(master)?;
    let playlist = text(audio_playlist(&master).ok_or(FetchError::Expired)?)?;
    let urls = segments(&playlist).ok_or_else(|| FetchError::Other(t.audio_empty.into()))?;

    let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<Vec<u8>, FetchError>)>();
    let mut parts: Vec<Vec<u8>> = vec![Vec::new(); urls.len()];
    let result = std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(urls.len()) {
            let (tx, urls, next, stop) = (tx.clone(), &urls, &next, &stop);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(url) = urls.get(i) else { return };
                    let limit = Duration::from_secs(30);
                    // Uma conexão que caiu no meio de dezenas de pedidos não
                    // derruba a música: o pedaço é pedido mais uma vez.
                    let part = match get(http, url, agent, limit) {
                        Err(FetchError::Other(_)) => get(http, url, agent, limit),
                        other => other,
                    };
                    if tx.send((i, part)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        let (mut done, mut total) = (0u64, 0usize);
        for (i, part) in rx {
            let part = part.inspect_err(|_| stop.store(true, Ordering::Relaxed))?;
            total += part.len();
            if total > MAX_BYTES {
                stop.store(true, Ordering::Relaxed);
                return Err(FetchError::Other(t.audio_too_long.into()));
            }
            parts[i] = part;
            done += 1;
            progress(done, Some(urls.len() as u64));
        }
        Ok(())
    });
    result?;
    let downloaded = started.elapsed().as_millis();
    let data = crate::m4a::from_adts(&parts).map_err(FetchError::Other)?;
    log::info!("{}: {} kB em {} pedaços, {downloaded} ms", r.video_id, data.len() / 1024, parts.len());
    Ok(Audio::from(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_original_audio_is_chosen_among_dubs() {
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:URI=\"https://m/itag/233/a.m3u8\",TYPE=AUDIO,GROUP-ID=\"233\",NAME=\"Default\",DEFAULT=YES\n\
            #EXT-X-MEDIA:URI=\"https://m/itag/234/es.m3u8\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Spanish\",DEFAULT=NO\n\
            #EXT-X-MEDIA:URI=\"https://m/itag/234/en.m3u8\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"English\",DEFAULT=YES\n";
        assert_eq!(audio_playlist(master), Some("https://m/itag/234/en.m3u8"));
        assert_eq!(audio_playlist("#EXTM3U\n"), None);
    }

    #[test]
    fn only_a_finished_playlist_gives_segments() {
        let vod = "#EXTM3U\n#EXTINF:6.2,\nhttps://a/1\n#EXTINF:4.0,\nhttps://a/2\n#EXT-X-ENDLIST\n";
        assert_eq!(segments(vod).unwrap(), ["https://a/1", "https://a/2"]);
        assert!(segments("#EXTM3U\n#EXTINF:6.2,\nhttps://a/1\n").is_none());
        assert!(segments("<html>erro</html>").is_none());
    }

    #[test]
    fn a_refusal_is_explained_in_the_words_the_order_knows() {
        let bot = json!({"playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "Sign in to confirm you’re not a bot"}});
        assert!(crate::ytdlp::is_bot_check(&read_player("a", &bot).unwrap_err()));
        let gone = json!({"playabilityStatus": {"status": "ERROR", "reason": "Video unavailable"}});
        assert!(read_player("a", &gone).unwrap_err().contains("indisponível"));
    }

    #[test]
    fn the_player_answer_gives_the_file_and_the_playlist() {
        let ok = json!({
            "playabilityStatus": {"status": "OK"},
            "videoDetails": {"lengthSeconds": "214"},
            "streamingData": {
                "hlsManifestUrl": "https://m/x.m3u8",
                "adaptiveFormats": [
                    {"itag": 251, "url": "https://a/opus"},
                    {"itag": 140, "url": "https://a/es?expire=5", "audioTrack": {"audioIsDefault": false}},
                    {"itag": 140, "url": "https://a/en?expire=1797632980", "contentLength": "3459077", "audioTrack": {"audioIsDefault": true}},
                ],
            },
        });
        let r = read_player("abc", &ok).unwrap();
        assert_eq!((r.url.as_str(), r.size, r.duration), ("https://a/en?expire=1797632980", Some(3_459_077), Some(214.0)));
        assert_eq!((r.expires_at, r.hls.as_deref()), (1_797_632_980, Some("https://m/x.m3u8")));
    }

    /// Contra o YouTube, sem yt-dlp: `cargo test -p musicfast-player --
    /// --ignored direto_live`.
    #[test]
    #[ignore]
    fn direto_live() {
        let http = crate::source::http_client();
        let direct = Direct::new(http.clone(), Arc::new(Client::new("pt", "BR").unwrap()));
        for id in ["djV11Xbc914", "60ItHLz5WEA", "fJ9rUzIMcZQ"] {
            let started = Instant::now();
            let r = direct.resolve(id).unwrap_or_else(|e| panic!("{id}: {e}"));
            let resolved = started.elapsed().as_millis();
            let audio = crate::source::fetch(&http, &r).unwrap_or_else(|_| panic!("{id}: download"));
            println!("{id}: endereço {resolved} ms, inteira {} ms", started.elapsed().as_millis());
            let t = Instant::now();
            let hls = fetch_hls(&http, &r, r.hls.as_deref().expect("HLS"), &mut |_, _| {}).unwrap_or_else(|_| panic!("{id}: HLS"));
            println!("{id}: pelo HLS {} ms", t.elapsed().as_millis());
            for audio in [audio, hls] {
                let duration = crate::source::Decoder::open(audio).expect("decodificador").duration.unwrap();
                assert!((duration - r.duration.unwrap()).abs() < 2.0, "{id}: {duration}");
            }
        }
    }
}
