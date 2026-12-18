//! Quanto uma música NOVA (fora do cache) leva do clique ao som, no motor de
//! verdade e em volume zero:
//!
//!     cargo run --release -p musicfast-player --example novas -- <pasta com bin/> <id> [<id>…]
//!
//! Cada música vai sozinha na fila e em uma pasta de dados nova, então nada
//! vem do disco nem da pré-carga. Uma que o app pula ou recusa sai como
//! "NÃO TOCOU" com o aviso que a tela mostraria.

use std::sync::Arc;
use std::time::{Duration, Instant};

use musicfast_player::{Command, Config, Player, Status};
use musicfast_ytm::{Client, Track};

fn main() {
    let mut args = std::env::args().skip(1);
    let base = std::path::PathBuf::from(args.next().expect("pasta"));
    let data = std::env::temp_dir().join(format!("musicfast-novas-{}", std::process::id()));
    let client = Arc::new(Client::new("pt", "BR").unwrap());
    // O visitante vem da primeira chamada ao catálogo, como no app; com
    // `MUSICFAST_ESTADO=<estado.json>`, o de uma instalação (o YouTube trata
    // sessões de jeitos diferentes, `direct`).
    if let Some(path) = std::env::var_os("MUSICFAST_ESTADO") {
        let state: serde_json::Value = serde_json::from_slice(&std::fs::read(path).expect("estado")).expect("JSON");
        client.set_visitor(state["visitor"].as_str().map(str::to_owned));
    }
    client.home().expect("página inicial");
    let mut player = Player::start(
        Config { bin_dir: base.join("bin"), cache_file: data.join("enderecos.json"), client, volume: 0.0, offline: None, played_dir: None },
        Arc::new(|| {}),
    );
    // O aquecimento do yt-dlp na abertura não disputa com a primeira.
    std::thread::sleep(Duration::from_secs(2));
    for id in args {
        let started = Instant::now();
        let before = player.snapshot().notice.map(|(n, _)| n);
        player.send(Command::PlayTracks { tracks: vec![Track { video_id: id.clone(), ..Track::default() }], index: 0 });
        loop {
            let s = player.snapshot();
            if s.status == Status::Playing && s.current().is_some_and(|t| t.video_id == id) && player.position() > 0.0 {
                let first = started.elapsed().as_millis();
                // Logo em seguida, um pulo para além do começo que já toca.
                let to = 100.0;
                let seeked = Instant::now();
                player.send(Command::Seek(to));
                std::thread::sleep(Duration::from_millis(5));
                while seeked.elapsed() < Duration::from_secs(20) && !(player.snapshot().status == Status::Playing && player.position() > to) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let s = player.snapshot();
                println!("{id}: {first} ms; pulo para {to:.0} s em {} ms (posição {:.1} de {:.1} s, {:?})", seeked.elapsed().as_millis(), player.position(), s.duration.unwrap_or(0.0), s.status);
                break;
            }
            if let Some((n, text)) = s.notice.filter(|(n, _)| Some(*n) != before) {
                println!("{id}: NÃO TOCOU em {} ms (aviso {n}: {text})", started.elapsed().as_millis());
                break;
            }
            if started.elapsed() > Duration::from_secs(45) {
                println!("{id}: NÃO TOCOU em 45 s ({:?}, {:?})", s.status, s.step);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    player.shutdown();
    let _ = std::fs::remove_dir_all(&data);
}
