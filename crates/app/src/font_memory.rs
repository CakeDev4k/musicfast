//! O que a procura pelas fontes instaladas achou, guardado para a próxima
//! abertura.
//!
//! **Por quê (medido em 18/12/2026).** Para os títulos em japonês, árabe e
//! afins, o `fastframe-fonts` abre todas as fontes do computador (400
//! famílias nesta máquina) e escolhe uma por escrita; a fonte escolhida para
//! a letra faz outra volta por todas. Com o disco quente são ~0,1 e ~0,5 s;
//! na primeira vez do dia, 4 s só a primeira volta, e até lá o título sai em
//! quadradinhos. Guardadas as escolhas, só os arquivos escolhidos são lidos.
//!
//! **Quando procura de novo:** se uma pasta de fontes mudou (instalar ou
//! apagar uma fonte muda a data da pasta) ou se um arquivo escolhido sumiu ou
//! mudou. Na dúvida, o caminho é o de antes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use fastframe_fonts::FontSetup;
use serde::{Deserialize, Serialize};

use crate::fonts::Family;

/// Muda quando o significado do arquivo muda (ou a escolha do
/// `fastframe-fonts`): o guardado antes não serve.
const VERSION: u32 = 1;

#[derive(Default, Serialize, Deserialize)]
struct Memory {
    version: u32,
    /// O idioma do sistema: decide entre os desenhos japonês, chinês e coreano.
    locale: String,
    /// As pastas de fontes e quando mudaram.
    dirs: Vec<(PathBuf, u64)>,
    fallbacks: Vec<Chosen>,
    families: Vec<Family>,
}

/// Uma fonte de reserva escolhida, e os ajustes dela ao lado da Inter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Chosen {
    name: String,
    path: PathBuf,
    len: u64,
    modified: u64,
    index: u32,
    scale: f32,
    y_offset_factor: f32,
}

static FILE: OnceLock<PathBuf> = OnceLock::new();
/// As duas procuras rodam em threads diferentes e gravam no mesmo arquivo.
static LOCK: Mutex<()> = Mutex::new(());

pub fn remember_in(path: &Path) {
    let _ = FILE.set(path.to_owned());
}

fn stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((meta.len(), modified.as_millis() as u64))
}

fn dirs_now() -> Vec<(PathBuf, u64)> {
    crate::fonts::font_dirs().into_iter().map(|d| (stamp(&d).map_or(0, |(_, m)| m), d)).map(|(m, d)| (d, m)).collect()
}

fn locale() -> String {
    format!("{:?}", musicfast_i18n::system())
}

/// O guardado, se ainda vale para as fontes de agora.
fn load(file: &Path) -> Memory {
    let fresh = || Memory { version: VERSION, locale: locale(), dirs: dirs_now(), ..Memory::default() };
    let Some(memory) = std::fs::read(file).ok().and_then(|b| serde_json::from_slice::<Memory>(&b).ok()) else { return fresh() };
    if memory.version == VERSION && memory.locale == locale() && memory.dirs == dirs_now() { memory } else { fresh() }
}

fn save(file: &Path, change: impl FnOnce(&mut Memory)) {
    let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut memory = load(file);
    change(&mut memory);
    let tmp = file.with_extension("tmp");
    let written = serde_json::to_vec(&memory).map_err(std::io::Error::other).and_then(|b| std::fs::write(&tmp, b)).and_then(|_| std::fs::rename(&tmp, file));
    if let Err(error) = written {
        log::debug!("fontes escolhidas não gravadas: {error}");
    }
}

/// As famílias instaladas: as guardadas, ou as que `scan` achar.
pub fn families(scan: impl FnOnce() -> Vec<Family>) -> Vec<Family> {
    let Some(file) = FILE.get() else { return scan() };
    let kept = load(file).families;
    if !kept.is_empty() {
        return kept;
    }
    let found = scan();
    save(file, |m| m.families = found.clone());
    found
}

/// A Inter e as fontes de reserva do sistema.
pub fn definitions() -> egui::FontDefinitions {
    let Some(file) = FILE.get() else { return FontSetup::default().definitions() };
    let started = std::time::Instant::now();
    if let Some(defs) = with_chosen(&load(file).fallbacks) {
        log::info!("fontes do sistema, as da última vez, em {} ms", started.elapsed().as_millis());
        return defs;
    }
    let defs = FontSetup::default().definitions();
    log::info!("fontes do sistema procuradas em {} ms", started.elapsed().as_millis());
    let chosen = chosen();
    if !chosen.is_empty() {
        save(file, |m| m.fallbacks = chosen);
    }
    defs
}

/// As definições com as fontes guardadas, como o `FontSetup` as montaria.
/// `None` se não há, ou se uma delas não é mais a mesma.
fn with_chosen(chosen: &[Chosen]) -> Option<egui::FontDefinitions> {
    if chosen.is_empty() {
        return None;
    }
    let mut defs = FontSetup::default().system_fallbacks(false).definitions();
    for c in chosen {
        if stamp(&c.path)? != (c.len, c.modified) {
            return None;
        }
        let mut data = egui::FontData::from_owned(std::fs::read(&c.path).ok()?);
        data.index = c.index;
        data.tweak.scale = c.scale;
        data.tweak.y_offset_factor = c.y_offset_factor;
        defs.font_data.insert(c.name.clone(), Arc::new(data));
        for family in defs.families.values_mut() {
            family.push(c.name.clone());
        }
    }
    Some(defs)
}

/// Os arquivos das fontes que o `fastframe-fonts` escolheu. Ele não diz de
/// onde leu cada uma: é o arquivo do mesmo tamanho e com os mesmos bytes.
/// Vazio se algum não foi achado (guardar pela metade esconderia uma escrita).
fn chosen() -> Vec<Chosen> {
    let mut files = Vec::new();
    for dir in crate::fonts::font_dirs() {
        crate::fonts::collect(&dir, &mut files, 0);
    }
    let files: Vec<(PathBuf, u64, u64)> = files.into_iter().filter_map(|p| stamp(&p).map(|(len, modified)| (p, len, modified))).collect();
    let find = |f: &fastframe_fonts::system::Fallback| {
        let same = |(path, len, _): &&(PathBuf, u64, u64)| *len == f.bytes.len() as u64 && std::fs::read(path).is_ok_and(|b| b == f.bytes);
        let (path, len, modified) = files.iter().find(same)?.clone();
        Some(Chosen { name: f.name.clone(), path, len, modified, index: f.index, scale: f.scale, y_offset_factor: f.y_offset_factor })
    };
    fastframe_fonts::system::fallbacks().iter().map(find).collect::<Option<Vec<_>>>().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Com as fontes lembradas, o egui recebe exatamente as mesmas que a
    /// procura completa daria: os mesmos bytes, índices, ajustes e ordem.
    #[test]
    fn the_remembered_fonts_are_the_ones_a_full_search_finds() {
        let chosen = chosen();
        if fastframe_fonts::system::fallbacks().is_empty() {
            return;
        }
        assert!(!chosen.is_empty(), "nenhum arquivo reconhecido");
        let started = std::time::Instant::now();
        let kept = with_chosen(&chosen).expect("as fontes guardadas");
        println!("{} fontes lidas em {} ms", chosen.len(), started.elapsed().as_millis());
        let full = FontSetup::default().definitions();
        assert_eq!(kept.families, full.families);
        assert!(kept.font_data.keys().eq(full.font_data.keys()));
        for (name, data) in &full.font_data {
            assert!(**data == *kept.font_data[name], "{name}");
        }
        // Um arquivo trocado desde então: procura de novo.
        let mut changed = chosen;
        changed[0].modified += 1;
        assert!(with_chosen(&changed).is_none());
    }

    #[test]
    fn a_changed_font_folder_forgets_everything() {
        let file = std::env::temp_dir().join(format!("musicfast-teste-fontes-{}.json", std::process::id()));
        let family = Family { name: "Teste".into(), faces: Vec::new() };
        save(&file, |m| m.families = vec![family.clone()]);
        assert_eq!(load(&file).families, [family]);
        let mut memory = load(&file);
        memory.dirs[0].1 += 1;
        std::fs::write(&file, serde_json::to_vec(&memory).unwrap()).unwrap();
        assert!(load(&file).families.is_empty());
        std::fs::write(&file, b"{").unwrap();
        assert!(load(&file).families.is_empty());
        let _ = std::fs::remove_file(&file);
    }
}
