//! Tocar YouTube Music: resolver (direto ou pelo yt-dlp), baixar (reqwest), decodificar
//! (Symphonia) e tocar (fastframe-audio), com a fila e o rádio do site.

pub mod direct;
pub mod disk_cache;
pub mod engine;
mod job;
pub mod m4a;
pub mod offline;
mod render;
pub mod source;
pub mod strategy;
pub mod ytdlp;

pub use engine::{Command, Config, MAX_VOLUME, Player, Repeat, Snapshot, Status, curve};
pub use offline::Offline;
