//! What Wikidata knows about a ship, with a small photo from Wikimedia Commons, so a
//! screen can show it without opening MarineTraffic's pages, which old browsers cannot.
//! Looked up when a ship is first opened, then kept on disk: a ship's facts rarely change.
//! Commons files far more ship photos by IMO number than Wikidata links, so a ship
//! without a Wikidata photo is looked for there too.

use crate::client;
use crate::util::{b64_encode, now, percent_decode, percent_encode, unescape_xml, write_private};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

const KEEP_FOUND: u64 = 90 * 86_400;
/// Someone may add the ship to Wikidata, so a miss is asked again after a week.
const KEEP_MISSING: u64 = 7 * 86_400;
const MAX_PHOTO: usize = 2 * 1024 * 1024;

/// Answers kept before this version are asked again (older ones never looked on Commons).
const VERSION: u64 = 2;

/// By MMSI: `{"at": epoch, "v": VERSION, "info": {...} | null}`.
type Cache = HashMap<String, Value>;

pub struct Vessels {
    dir: PathBuf,
    cache: Mutex<Cache>,
}

impl Vessels {
    pub fn open(dir: &std::path::Path) -> Vessels {
        let file = dir.join("vessels.json");
        let cache = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Vessels { dir: dir.to_path_buf(), cache: Mutex::new(cache) }
    }

    /// The ship's facts, `{}` when nothing is known. A photo comes inline as base64:
    /// the page may load images only from oldpad.
    pub fn get(&self, mmsi: u32, imo: Option<u64>, name: &str) -> Result<Value, String> {
        let key = mmsi.to_string();
        let cached = self.cache.lock().unwrap().get(&key).cloned();
        let fresh = cached.as_ref().is_some_and(|c| {
            let keep = if c["info"].is_null() { KEEP_MISSING } else { KEEP_FOUND };
            c["v"].as_u64() == Some(VERSION) && now().saturating_sub(c["at"].as_u64().unwrap_or(0)) < keep
        });
        let info = match cached {
            Some(c) if fresh => c["info"].clone(),
            _ => {
                let info = self.lookup(mmsi, imo, name)?;
                let mut cache = self.cache.lock().unwrap();
                cache.insert(key, json!({ "at": now(), "v": VERSION, "info": info }));
                let bytes = serde_json::to_vec(&*cache).map_err(|e| e.to_string())?;
                drop(cache);
                if let Err(e) = write_private(&self.dir.join("vessels.json"), &bytes) {
                    eprintln!("vessels: could not save: {e}");
                }
                info
            }
        };
        let mut out = if info.is_null() { json!({}) } else { info };
        if let Some(q) = out["photo"].as_str().map(String::from) {
            match std::fs::read(self.photo_file(&q)) {
                Ok(b) => out["photo"] = json!({ "type": "image/jpeg", "data": b64_encode(&b) }),
                Err(_) => _ = out.as_object_mut().map(|o| o.remove("photo")),
            }
        }
        Ok(out)
    }

    fn photo_file(&self, q: &str) -> PathBuf {
        self.dir.join("vessels").join(format!("{q}.jpg"))
    }

    fn lookup(&self, mmsi: u32, imo: Option<u64>, name: &str) -> Result<Value, String> {
        let by_imo = imo.map(|i| format!("{{ ?s wdt:P458 \"{i}\" . BIND(0 AS ?o) }} UNION ")).unwrap_or_default();
        let query = format!(
            "SELECT ?s ?sLabel ?sDescription ?img ?built ?gt ?pax ?flagLabel ?portLabel ?operatorLabel ?ownerLabel ?builderLabel WHERE {{ \
             {by_imo}{{ ?s wdt:P587 \"{mmsi:09}\" . BIND(1 AS ?o) }} \
             OPTIONAL {{ ?s wdt:P18 ?img }} OPTIONAL {{ ?s wdt:P571 ?built }} OPTIONAL {{ ?s wdt:P1093 ?gt }} OPTIONAL {{ ?s wdt:P1083 ?pax }} \
             OPTIONAL {{ ?s wdt:P8047 ?flag }} OPTIONAL {{ ?s wdt:P532 ?port }} OPTIONAL {{ ?s wdt:P137 ?operator }} \
             OPTIONAL {{ ?s wdt:P127 ?owner }} OPTIONAL {{ ?s wdt:P176 ?builder }} \
             SERVICE wikibase:label {{ bd:serviceParam wikibase:language \"nb,nn,en\". }} }} ORDER BY ?o LIMIT 1"
        );
        let r = client::request("https://query.wikidata.org", "GET", &format!("/sparql?query={}", percent_encode(&query)), &[("Accept", "application/sparql-results+json")], None)?;
        if r.status != 200 {
            return Err(format!("Wikidata answered {}", r.status));
        }
        let (mut info, image) = parse(&r.json()?).unwrap_or((json!({}), None));
        // Named after the Wikidata item, or else the IMO number: either way only letters and digits.
        let (file, id) = match (image, imo) {
            (Some(f), _) => (Some(f), info["q"].as_str().unwrap_or_default().to_string()),
            (None, Some(i)) => (self.commons_file(i, name)?, format!("imo{i}")),
            (None, None) => (None, String::new()),
        };
        if let Some(file) = file {
            // Without its photo the answer is not kept, so the photo is tried again next time.
            let (bytes, credit) = self.photo(&file)?;
            std::fs::create_dir_all(self.dir.join("vessels")).map_err(|e| e.to_string())?;
            write_private(&self.photo_file(&id), &bytes).map_err(|e| e.to_string())?;
            info["photo"] = json!(id);
            info["credit"] = json!(credit);
        }
        Ok(if info.as_object().is_some_and(|o| o.is_empty()) { Value::Null } else { info })
    }

    /// A photo from Commons' `IMO <number>` category, which holds photos of the ship
    /// or, more often, the ship's own category.
    fn commons_file(&self, imo: u64, name: &str) -> Result<Option<String>, String> {
        let members = |cat: &str, kind: &str| -> Result<Vec<(u64, String)>, String> {
            let path = format!("/w/api.php?action=query&format=json&formatversion=2&list=categorymembers&cmlimit=50&cmtype={kind}&cmtitle={}", percent_encode(cat));
            let r = client::request("https://commons.wikimedia.org", "GET", &path, &[], None)?;
            if r.status != 200 {
                return Err(format!("Commons answered {}", r.status));
            }
            let v = r.json()?;
            Ok(v["query"]["categorymembers"].as_array().into_iter().flatten()
                .filter_map(|m| Some((m["ns"].as_u64()?, m["title"].as_str()?.to_string())))
                .collect())
        };
        let mut files = Vec::new();
        for (ns, title) in members(&format!("Category:IMO {imo}"), "file|subcat")? {
            match ns {
                6 => files.push(title),
                // Usually one: the ship under its name. More are rare and would cost a request each.
                14 if files.is_empty() => files.extend(members(&title, "file")?.into_iter().map(|(_, t)| t)),
                _ => {}
            }
        }
        Ok(pick(&files, imo, name))
    }

    /// A 500 px wide JPEG of a Commons file, and who to credit for it.
    fn photo(&self, file: &str) -> Result<(Vec<u8>, String), String> {
        let path = format!(
            "/w/api.php?action=query&format=json&formatversion=2&prop=imageinfo&iiprop=url|extmetadata&iiextmetadatafilter=Artist|LicenseShortName&iiurlwidth=480&titles={}",
            percent_encode(&format!("File:{file}"))
        );
        let r = client::request("https://commons.wikimedia.org", "GET", &path, &[], None)?;
        let ii = &r.json()?["query"]["pages"][0]["imageinfo"][0];
        let meta = &ii["extmetadata"];
        let credit = [strip_tags(meta["Artist"]["value"].as_str().unwrap_or("")), meta["LicenseShortName"]["value"].as_str().unwrap_or("").to_string()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        let url = ii["thumburl"].as_str().ok_or("Commons gave no thumbnail")?;
        // The address comes from Commons' answer: only Wikimedia's own hosts, never the home network.
        let rest = url.strip_prefix("https://").ok_or("thumbnail is not https")?;
        let (host, path) = rest.split_once('/').ok_or("bad thumbnail address")?;
        if !host.ends_with(".wikimedia.org") {
            return Err(format!("thumbnail on {host}"));
        }
        let r = client::request_public(&format!("https://{host}"), "GET", &format!("/{path}"), &[("Accept", "image/jpeg")], None)?;
        if r.status != 200 || r.body.len() > MAX_PHOTO || !r.headers.get("content-type").is_some_and(|t| t.starts_with("image/jpeg")) {
            return Err(format!("thumbnail: {} {:?}", r.status, r.headers.get("content-type")));
        }
        Ok((r.body, credit))
    }
}

/// The facts from Wikidata's answer, and the Commons file name of its photo.
fn parse(answer: &Value) -> Option<(Value, Option<String>)> {
    let row = answer["results"]["bindings"].get(0)?;
    let get = |k: &str| row[k]["value"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let q = get("s")?.rsplit('/').next()?.to_string();
    // Also used as a file name, so nothing but a Wikidata id.
    if !(q.starts_with('Q') && q.len() > 1 && q[1..].bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let mut info = Map::new();
    info.insert("q".into(), json!(q));
    // Without a label of their own, items are named by their id.
    if let Some(name) = get("sLabel").filter(|n| *n != q) {
        info.insert("name".into(), json!(name));
    }
    for (key, var) in [("desc", "sDescription"), ("flag", "flagLabel"), ("port", "portLabel"), ("operator", "operatorLabel"), ("owner", "ownerLabel"), ("builder", "builderLabel")] {
        // An unnamed linked item comes back as its id: no use on a screen.
        if let Some(v) = get(var).filter(|v| !(v.starts_with('Q') && v[1..].bytes().all(|b| b.is_ascii_digit()))) {
            info.insert(key.into(), json!(v));
        }
    }
    if let Some(year) = get("built").and_then(|d| d.get(..4).filter(|y| y.bytes().all(|b| b.is_ascii_digit())).map(String::from)) {
        info.insert("built".into(), json!(year));
    }
    for (key, var) in [("gt", "gt"), ("pax", "pax")] {
        if let Some(n) = get(var).and_then(|v| v.parse::<f64>().ok()).filter(|n| *n > 0.0) {
            info.insert(key.into(), json!(n.round() as u64));
        }
    }
    let image = get("img").and_then(|u| u.split_once("Special:FilePath/").map(|(_, f)| percent_decode(f)));
    Some((Value::Object(info), image))
}

/// Prefers a file named for the ship, since a category may also hold harbour views
/// or photos of its parts. Returns the name without `File:`.
fn pick(files: &[String], imo: u64, name: &str) -> Option<String> {
    let name = name.trim().to_lowercase();
    let by = |f: &dyn Fn(&str) -> bool| files.iter().find(|t| f(&t.to_lowercase())).cloned();
    by(&|t| t.contains(&imo.to_string()))
        .or_else(|| by(&|t| name.len() > 2 && t.contains(&name)))
        .or_else(|| files.first().cloned())
        .and_then(|t| t.strip_prefix("File:").map(String::from))
        .filter(|t| { let t = t.to_lowercase(); t.ends_with(".jpg") || t.ends_with(".jpeg") })
}

/// Commons gives the photographer as HTML, usually a link to their user page.
fn strip_tags(html: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in html.chars() {
        match c {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => out.push(c),
            _ => {}
        }
    }
    let text = unescape_xml(out.split_whitespace().collect::<Vec<_>>().join(" ").as_str());
    text.chars().take(80).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_wikidatas_answer() {
        let answer = json!({ "results": { "bindings": [{
            "s": { "value": "http://www.wikidata.org/entity/Q28026628" },
            "sLabel": { "value": "MF «Bastø VI»" },
            "sDescription": { "value": "norsk bilferge" },
            "img": { "value": "http://commons.wikimedia.org/wiki/Special:FilePath/The%20MF%20Bast%C3%B8%20VI%20in%20Moss%2C%20Norway%2001.jpg" },
            "built": { "value": "2017-01-01T00:00:00Z" },
            "gt": { "value": "7870" },
            "operatorLabel": { "value": "Bastø Fosen" },
            "ownerLabel": { "value": "Q123456" },
        }] } });
        let (info, image) = parse(&answer).unwrap();
        assert_eq!(info, json!({ "q": "Q28026628", "name": "MF «Bastø VI»", "desc": "norsk bilferge", "built": "2017", "gt": 7870, "operator": "Bastø Fosen" }));
        assert_eq!(image.as_deref(), Some("The MF Bastø VI in Moss, Norway 01.jpg"));
        assert!(parse(&json!({ "results": { "bindings": [] } })).is_none(), "no such ship");
        assert!(parse(&json!({ "results": { "bindings": [{ "s": { "value": "http://x/../../etc" } }] } })).is_none(), "the id names a file");
    }

    #[test]
    fn picks_a_photo_named_for_the_ship() {
        let files = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let harbour = files(&["File:Blick auf die Förde.jpg", "File:Color Magic in Oslo.jpg", "File:9349863 Color Magic 2007.jpg"]);
        assert_eq!(pick(&harbour, 9_349_863, "COLOR MAGIC").as_deref(), Some("9349863 Color Magic 2007.jpg"));
        assert_eq!(pick(&harbour[..2], 9_349_863, "COLOR MAGIC").as_deref(), Some("Color Magic in Oslo.jpg"));
        assert_eq!(pick(&harbour[..1], 9_349_863, "COLOR MAGIC").as_deref(), Some("Blick auf die Förde.jpg"), "any photo of the category beats none");
        assert_eq!(pick(&files(&["File:Plan.svg"]), 1, "X"), None, "only photos");
        assert_eq!(pick(&[], 1, "X"), None);
    }

    #[test]
    fn credits_in_plain_text() {
        assert_eq!(strip_tags("<a href=\"//commons.wikimedia.org/wiki/User:Ulf\" title=\"x\">Ulf  Larsen</a> &amp; co"), "Ulf Larsen & co");
    }

    #[test]
    fn a_known_miss_is_not_asked_again() {
        let dir = std::env::temp_dir().join(format!("oldpad-vessels-{}", crate::util::random_code(8)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vessels.json"), serde_json::to_vec(&json!({ "257000000": { "at": now(), "v": VERSION, "info": null } })).unwrap()).unwrap();
        // Served from the file: no network in tests.
        assert_eq!(Vessels::open(&dir).get(257_000_000, None, "").unwrap(), json!({}));
    }

    #[test]
    #[ignore = "asks Wikidata and Commons over the internet"]
    fn looks_up_a_real_ferry() {
        let dir = std::env::temp_dir().join(format!("oldpad-vessels-{}", crate::util::random_code(8)));
        let v = Vessels::open(&dir).get(257_847_600, Some(9_769_219), "BASTO VI").unwrap();
        assert_eq!(v["q"], "Q28026628");
        assert!(v["photo"]["data"].as_str().unwrap().len() > 10_000 && v["credit"].as_str().unwrap().contains("CC"), "{v:?}");
        assert_eq!(Vessels::open(&dir).get(257_847_600, None, "").unwrap(), v, "kept on disk");
        // In Wikidata without a photo; Commons has photos under its IMO number.
        let v = Vessels::open(&dir).get(257_999_999, Some(9_152_507), "").unwrap();
        assert!(v["q"].is_string() && v["photo"]["data"].as_str().unwrap().len() > 10_000, "{v:?}");
    }
}
