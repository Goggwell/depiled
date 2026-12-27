//! Steam's local cache of store data for every app the client knows about
//! (`appcache/appinfo/`, or `appcache/appinfo.vdf` before December 2026): names, types, tags,
//! store flags and review scores.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::vdf::{BinaryReader, Value};

const V27: u32 = 0x0756_4427;
const V28: u32 = 0x0756_4428;
const V29: u32 = 0x0756_4429;
/// One of the 256 files Steam has split the cache into since December 2026.
const SHARD: u32 = 0x0756_442A;
/// Sizes of a shard's header and of each app's entry in the index after it.
const SHARD_HEADER: usize = 44;
const SHARD_ENTRY: usize = 80;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Kind {
    Game,
    Demo,
    Dlc,
    Tool,
    Application,
    Music,
    Video,
    Beta,
    #[default]
    Other,
}

impl Kind {
    fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "game" => Kind::Game,
            "demo" => Kind::Demo,
            "dlc" => Kind::Dlc,
            "tool" => Kind::Tool,
            "application" => Kind::Application,
            "music" => Kind::Music,
            "video" | "series" | "episode" => Kind::Video,
            "beta" => Kind::Beta,
            _ => Kind::Other,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AppInfo {
    pub appid: u32,
    pub name: String,
    pub kind: Kind,
    pub tags: Vec<u32>,
    pub categories: Vec<u32>,
    pub metacritic: u32,
    pub review_percent: u32,
    /// Unix seconds, 0 if unknown.
    pub release: u64,
    pub developers: Vec<String>,
    pub publishers: Vec<String>,
    /// Free to play, so it shows in the library once launched even without a license.
    pub free: bool,
    pub extras: Extras,
    /// Steam's change number for the app's info. It goes up whenever the store page, a branch
    /// or a depot changes, so an unchanged number means nothing about the game has.
    pub change: u32,
    /// Roughly what installing it on Windows downloads, in bytes: the depots for Windows (or
    /// for every system), in English or no particular language, leaving out DLC and shared
    /// redistributables. 0 if Steam lists no sizes.
    pub download_bytes: u64,
}

/// Store details used for filters. Zero means unknown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Extras {
    /// Steam Deck: 1 unsupported, 2 playable, 3 verified.
    pub deck: u8,
    /// 1 partial, 2 full controller support.
    pub controller: u8,
    /// Bits: 1 Windows, 2 macOS, 4 Linux.
    pub platforms: u8,
    pub vr: bool,
    pub early_access: bool,
}

const TAG_EARLY_ACCESS: u32 = 493;
const TAG_VR: u32 = 21978;
/// Store categories for VR support, VR supported and VR only.
const VR_CATEGORIES: [u32; 3] = [31, 53, 54];

/// The files Steam splits the cache into (`appcache/appinfo/appinfo_00.vdf` to `appinfo_ff.vdf`).
/// Empty for a Steam client that still keeps a single file.
fn shards(appcache: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(appcache.join("appinfo"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("appinfo_") && n.ends_with(".vdf")))
        .collect();
    files.sort();
    files
}

/// Reads the split cache if Steam has one, and the single file otherwise. A shard that can't be
/// read is an error: leaving out its games would look as if they had left the library.
pub fn load(steam_dir: &Path) -> Result<HashMap<u32, AppInfo>> {
    let appcache = steam_dir.join("appcache");
    let mut files = shards(&appcache);
    if files.is_empty() {
        files.push(appcache.join("appinfo.vdf"));
    }
    let mut apps = HashMap::new();
    for file in files {
        let data = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
        apps.extend(parse(&data).with_context(|| format!("reading {}", file.display()))?);
    }
    Ok(apps)
}

pub fn parse(data: &[u8]) -> Result<HashMap<u32, AppInfo>> {
    let mut r = BinaryReader::new(data);
    let magic = r.u32()?;
    if magic == SHARD {
        return parse_shard(data);
    }
    if ![V27, V28, V29].contains(&magic) {
        bail!("appinfo.vdf has an unknown format (0x{magic:08x})");
    }
    let _universe = r.u32()?;

    // Newer files keep every key once in a table at the end, and refer to it by index.
    let table: Option<Vec<String>> = if magic == V29 {
        let offset = r.u64()? as usize;
        let mut t = BinaryReader::new(data.get(offset..).context("string table offset out of range")?);
        let count = t.u32()? as usize;
        let mut strings = Vec::with_capacity(count);
        for _ in 0..count {
            strings.push(t.cstr()?);
        }
        Some(strings)
    } else {
        None
    };

    let mut apps = HashMap::new();
    loop {
        let appid = r.u32()?;
        if appid == 0 {
            break;
        }
        let size = r.u32()? as usize;
        let start = r.pos;
        let end = start.checked_add(size).filter(|&e| e <= data.len()).context("app entry runs past the end")?;
        // info state, last updated, access token, sha1, change number, binary sha1
        let header = 4 + 4 + 8 + 20 + 4 + if magic == V27 { 0 } else { 20 };
        let change = data.get(start + 36..start + 40).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let kv = data.get(start + header..end).context("app entry is too short")?;
        if let Some(info) = read_app(appid, change, kv, table.as_deref()) {
            apps.insert(appid, info);
        }
        r.pos = end;
    }
    Ok(apps)
}

/// One file of the split cache: a header, an index of its apps, its own table of keys, then
/// each app's key-values. The four parts follow each other and fill the file exactly.
fn parse_shard(data: &[u8]) -> Result<HashMap<u32, AppInfo>> {
    let mut r = BinaryReader::new(data);
    // magic, universe, this shard's number, number of shards
    r.bytes(4 * 4)?;
    let count = r.u32()? as usize;
    let index_size = r.u32()? as usize;
    let key_count = r.u32()? as usize;
    let keys_size = r.u32()? as usize;
    let apps_size = r.u32()? as usize;
    // Steam rewrites these files as it runs, so make sure this is a whole one.
    let expected = [index_size, keys_size, apps_size].iter().try_fold(SHARD_HEADER, |sum, &n| sum.checked_add(n));
    if count.checked_mul(SHARD_ENTRY) != Some(index_size) || expected != Some(data.len()) {
        bail!("app info file is incomplete or has an unknown layout");
    }

    let index = &data[SHARD_HEADER..SHARD_HEADER + index_size];
    let mut keys = BinaryReader::new(&data[SHARD_HEADER + index_size..data.len() - apps_size]);
    let table = (0..key_count).map(|_| keys.cstr()).collect::<Result<Vec<String>>>()?;
    let bodies = &data[data.len() - apps_size..];

    let mut apps = HashMap::new();
    for entry in index.as_chunks::<SHARD_ENTRY>().0 {
        // app, offset, size, info state, change number, last updated, access token, sha1, ...
        let mut e = BinaryReader::new(entry);
        let (appid, offset, size, _state, change) = (e.u32()?, e.u32()? as usize, e.u32()? as usize, e.u32()?, e.u32()?);
        let end = offset.checked_add(size).context("app entry runs past the end")?;
        let body = bodies.get(offset..end).context("app entry runs past the end")?;
        // The key-values follow their sha1.
        let kv = body.get(20..).context("app entry is too short")?;
        if let Some(info) = read_app(appid, change, kv, Some(&table)) {
            apps.insert(appid, info);
        }
    }
    Ok(apps)
}

/// Reads one app's key-values. None if they're damaged or describe nothing Depiled shows.
fn read_app(appid: u32, change: u32, kv: &[u8], strings: Option<&[String]>) -> Option<AppInfo> {
    let items = BinaryReader { data: kv, pos: 0, strings }.object().ok()?;
    Some(AppInfo { change, ..extract(appid, &Value::Obj(items))? })
}

/// Adds up the sizes Steam lists for the depots a Windows player in English would get.
fn download_bytes(app: &Value) -> u64 {
    let Some(depots) = app.get("depots") else { return 0 };
    depots
        .entries()
        .iter()
        .filter(|(id, d)| id.parse::<u32>().is_ok() && matches!(d, Value::Obj(_)))
        .filter(|(_, d)| {
            let config = d.get("config");
            let os = config.and_then(|c| c.get("oslist")).and_then(Value::as_str).unwrap_or_default();
            let language = config.and_then(|c| c.get("language")).and_then(Value::as_str).unwrap_or_default();
            (os.is_empty() || os.contains("windows"))
                && (language.is_empty() || language == "english")
                && d.get("dlcappid").is_none()
                && d.get("sharedinstall").and_then(Value::as_i64) != Some(1)
                && d.get("depotfromapp").is_none()
        })
        // Newer files give each depot's size under its public manifest; older ones as maxsize.
        .filter_map(|(_, d)| d.path(&["manifests", "public", "size"]).or_else(|| d.get("maxsize")).and_then(Value::as_i64))
        .map(|n| n.max(0) as u64)
        .sum()
}

fn extract(appid: u32, root: &Value) -> Option<AppInfo> {
    let app = root.get("appinfo")?;
    let common = app.get("common")?;
    let num = |v: Option<&Value>| v.and_then(Value::as_i64).unwrap_or(0).max(0) as u64;

    let tags: Vec<u32> = common.get("store_tags").map(|t| t.entries().iter().filter_map(|(_, v)| v.as_i64()).map(|v| v as u32).collect()).unwrap_or_default();
    let categories: Vec<u32> = common
        .get("category")
        .map(|c| c.entries().iter().filter_map(|(k, _)| k.strip_prefix("category_")?.parse().ok()).collect())
        .unwrap_or_default();

    let mut developers = Vec::new();
    let mut publishers = Vec::new();
    for (_, a) in common.get("associations").map(Value::entries).unwrap_or_default() {
        let (Some(kind), Some(name)) = (a.get("type").and_then(Value::as_str), a.get("name").and_then(Value::as_str)) else { continue };
        match kind {
            "developer" => developers.push(name.to_owned()),
            "publisher" => publishers.push(name.to_owned()),
            _ => {}
        }
    }
    let os = common.get("oslist").and_then(Value::as_str).unwrap_or_default();
    let extras = Extras {
        deck: common.path(&["steam_deck_compatibility", "category"]).and_then(Value::as_i64).unwrap_or(0).clamp(0, 3) as u8,
        controller: match common.get("controller_support").and_then(Value::as_str) {
            Some("full") => 2,
            Some("partial") => 1,
            _ => 0,
        },
        platforms: [("windows", 1), ("macos", 2), ("linux", 4)].iter().filter(|(n, _)| os.contains(n)).map(|(_, b)| b).sum(),
        vr: tags.contains(&TAG_VR) || VR_CATEGORIES.iter().any(|c| categories.contains(c)),
        early_access: tags.contains(&TAG_EARLY_ACCESS),
    };
    let release = [common.get("steam_release_date"), common.get("original_release_date")].into_iter().map(num).find(|&t| t > 0).unwrap_or(0);

    Some(AppInfo {
        appid,
        name: common.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
        kind: Kind::parse(common.get("type").and_then(Value::as_str).unwrap_or_default()),
        tags,
        categories,
        metacritic: num(common.get("metacritic_score")) as u32,
        review_percent: num(common.get("review_percentage")) as u32,
        release,
        developers,
        publishers,
        free: [app.path(&["extended", "isfreeapp"]), common.get("isfreeapp")].into_iter().any(|v| v.and_then(Value::as_i64) == Some(1)),
        extras,
        change: 0,
        download_bytes: download_bytes(app),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: [&str; 4] = ["appinfo", "common", "name", "type"];

    /// An app's key-values, with keys given as indexes into `KEYS`.
    fn key_values(name: &str) -> Vec<u8> {
        let mut b = Vec::new();
        for key in [0u32, 1] {
            b.push(0x00);
            b.extend(key.to_le_bytes());
        }
        for (key, text) in [(2u32, name), (3, "Game")] {
            b.push(0x01);
            b.extend(key.to_le_bytes());
            b.extend(text.as_bytes());
            b.push(0);
        }
        b.extend([0x08; 3]);
        b
    }

    fn keys() -> Vec<u8> {
        KEYS.iter().flat_map(|k| k.bytes().chain([0])).collect()
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// A shard as Steam writes it, from (app, change number, name).
    fn shard(number: u32, apps: &[(u32, u32, &str)]) -> Vec<u8> {
        let (mut index, mut bodies) = (Vec::new(), Vec::new());
        for &(appid, change, name) in apps {
            let body = [vec![0xAA; 20], key_values(name)].concat();
            let mut entry = words(&[appid, bodies.len() as u32, body.len() as u32, 0x40, change, 1_797_600_000]);
            entry.resize(SHARD_ENTRY, 0);
            index.extend(entry);
            bodies.extend(body);
        }
        let keys = keys();
        let sizes = [apps.len(), index.len(), KEYS.len(), keys.len(), bodies.len()].map(|n| n as u32);
        [words(&[SHARD, 1, number, 256]), words(&sizes), vec![0xCC; 8], index, keys, bodies].concat()
    }

    /// The single file (format 29) older Steam clients write.
    fn single(apps: &[(u32, u32, &str)]) -> Vec<u8> {
        let mut entries = Vec::new();
        for &(appid, change, name) in apps {
            let kv = key_values(name);
            entries.extend(words(&[appid, 60 + kv.len() as u32]));
            entries.extend([0; 4 + 4 + 8 + 20]);
            entries.extend(change.to_le_bytes());
            entries.extend([0; 20]);
            entries.extend(kv);
        }
        entries.extend([0; 4]);
        let table = 16 + entries.len() as u64;
        [words(&[V29, 1]), table.to_le_bytes().to_vec(), entries, words(&[KEYS.len() as u32]), keys()].concat()
    }

    fn steam_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("depiled-appinfo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("appcache")).unwrap();
        dir
    }

    fn found(apps: &HashMap<u32, AppInfo>, appid: u32) -> (&str, u32) {
        let a = &apps[&appid];
        assert_eq!((a.appid, &a.kind), (appid, &Kind::Game));
        (&a.name, a.change)
    }

    #[test]
    fn the_split_cache_is_read_whole() {
        let steam = steam_dir("split");
        let folder = steam.join("appcache").join("appinfo");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("appinfo_00.vdf"), shard(0, &[(400, 7, "Portal"), (620, 8, "Portal 2")])).unwrap();
        std::fs::write(folder.join("appinfo_01.vdf"), shard(1, &[])).unwrap();
        std::fs::write(folder.join("appinfo_ff.vdf"), shard(255, &[(70, 9, "Half-Life")])).unwrap();
        std::fs::write(folder.join("notes.txt"), "not Steam's").unwrap();
        // Left behind by an older client: the split cache is the one kept up to date.
        std::fs::write(steam.join("appcache").join("appinfo.vdf"), single(&[(400, 1, "Old name")])).unwrap();

        let apps = load(&steam).unwrap();
        assert_eq!(apps.len(), 3);
        assert_eq!(found(&apps, 400), ("Portal", 7));
        assert_eq!(found(&apps, 620), ("Portal 2", 8));
        assert_eq!(found(&apps, 70), ("Half-Life", 9));
        std::fs::remove_dir_all(&steam).unwrap();
    }

    #[test]
    fn the_single_file_is_still_read() {
        let steam = steam_dir("single");
        std::fs::write(steam.join("appcache").join("appinfo.vdf"), single(&[(400, 7, "Portal"), (620, 8, "Portal 2")])).unwrap();
        let apps = load(&steam).unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(found(&apps, 400), ("Portal", 7));
        assert_eq!(found(&apps, 620), ("Portal 2", 8));
        std::fs::remove_dir_all(&steam).unwrap();
    }

    #[test]
    fn a_damaged_shard_is_an_error_not_missing_games() {
        let whole = shard(0, &[(400, 7, "Portal")]);
        for len in 4..whole.len() {
            assert!(parse(&whole[..len]).is_err(), "cut to {len} bytes");
        }
        let steam = steam_dir("damaged");
        let folder = steam.join("appcache").join("appinfo");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("appinfo_00.vdf"), &whole).unwrap();
        std::fs::write(folder.join("appinfo_01.vdf"), &whole[..60]).unwrap();
        assert!(format!("{:#}", load(&steam).unwrap_err()).contains("appinfo_01.vdf"));
        std::fs::remove_dir_all(&steam).unwrap();
    }

    #[test]
    fn a_missing_cache_names_the_file() {
        let steam = steam_dir("missing");
        assert!(format!("{:#}", load(&steam).unwrap_err()).contains("appinfo.vdf"));
        std::fs::remove_dir_all(&steam).unwrap();
    }
}
