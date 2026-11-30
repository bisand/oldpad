//! Ships nearby, from an AIS receiver's NMEA stream (`!AIVDM` lines over TCP,
//! e.g. socat in front of rtl_ais, or AIS-catcher). One entity, `ships`: the
//! nearest ships within a radius of home, for the tablet's radar card, and a log of
//! every ship that came within it (its `history`), for the ship log.

use super::{Capability, Entity, Event, Field, FieldKind, Instance, Kind, Sink};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::io::{BufRead, BufReader};
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn kind() -> Kind {
    Kind {
        id: "ais",
        name: "Ships nearby (AIS)",
        description: "Boats and ships around you, from your own AIS receiver.",
        fields: vec![
            Field { key: "address", label: "NMEA stream", kind: FieldKind::Text, required: true, placeholder: "192.168.1.20:12123", help: "host:port of a TCP port that sends !AIVDM lines (socat in front of rtl_ais, AIS-catcher), or udp:PORT to listen for the receiver's UDP, broadcasts included. UDP broadcasts only reach oldpad if it runs on the same network, e.g. on a Pi, not inside Kubernetes." },
            Field { key: "latitude", label: "Home latitude", kind: FieldKind::Number, required: true, placeholder: "59.91", help: "The middle of the radar. Right-click a place in a map app to copy its coordinates." },
            Field { key: "longitude", label: "Home longitude", kind: FieldKind::Number, required: true, placeholder: "10.75", help: "" },
            Field { key: "radius", label: "Radius (km)", kind: FieldKind::Number, required: false, placeholder: "20", help: "Ships further away are left out. 20 km if empty." },
            Field { key: "forget", label: "Hide after (minutes)", kind: FieldKind::Number, required: false, placeholder: "20", help: "How long a ship stays after its last report. Anchored ships report every 3 minutes, small boats less often. Ships unheard for 5 minutes are shown faded." },
        ],
        test,
        start,
    }
}

const SHOWN: usize = 25; // nearest ships sent to screens

struct Config {
    address: String,
    home: (f64, f64),
    radius: f64,
    forget: Duration, // a moored ship reports every 3 min, class B less often
}

fn config(c: &Map<String, Value>) -> Result<Config, String> {
    let address = c.get("address").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if address.rsplit_once(':').and_then(|(_, p)| p.trim().parse::<u16>().ok()).is_none() {
        return Err("the NMEA stream needs host:port, or udp:PORT".into());
    }
    let lat = c.get("latitude").and_then(Value::as_f64).ok_or("latitude is required")?;
    let lon = c.get("longitude").and_then(Value::as_f64).ok_or("longitude is required")?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err("coordinates are out of range".into());
    }
    let radius = c.get("radius").and_then(Value::as_f64).filter(|r| *r > 0.0 && *r <= 500.0).unwrap_or(20.0);
    let forget = Duration::from_secs(c.get("forget").and_then(Value::as_f64).filter(|m| *m >= 1.0 && *m <= 24.0 * 60.0).unwrap_or(20.0) as u64 * 60);
    Ok(Config { address, home: (lat, lon), radius, forget })
}

fn connect(address: &str) -> Result<BufReader<TcpStream>, String> {
    let addr = address.to_socket_addrs().map_err(|e| format!("{address}: {e}"))?.next().ok_or("no address")?;
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| format!("cannot reach {address}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    Ok(BufReader::new(s))
}

/// Where the NMEA comes from: a TCP stream, or UDP datagrams (`udp:PORT`, broadcasts included).
enum Source {
    Tcp(BufReader<TcpStream>),
    Udp(UdpSocket, Vec<u8>),
}

impl Source {
    fn open(address: &str) -> Result<Self, String> {
        let Some(port) = address.strip_prefix("udp:") else { return connect(address).map(Source::Tcp) };
        let port: u16 = port.trim().parse().map_err(|_| "udp:PORT needs a port number")?;
        let s = UdpSocket::bind(("0.0.0.0", port)).map_err(|e| format!("cannot listen on UDP port {port}: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(2))).ok();
        Ok(Source::Udp(s, vec![0; 4096]))
    }

    /// The next lines. A timeout is an error of kind WouldBlock or TimedOut.
    fn lines(&mut self) -> std::io::Result<Vec<String>> {
        match self {
            Source::Tcp(r) => {
                let mut line = String::new();
                match r.read_line(&mut line)? {
                    0 => Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the stream closed")),
                    _ => Ok(vec![line]),
                }
            }
            Source::Udp(s, buf) => {
                let n = s.recv(buf)?; // a datagram may hold several sentences
                Ok(String::from_utf8_lossy(&buf[..n]).lines().map(str::to_string).collect())
            }
        }
    }
}

fn test(c: &Map<String, Value>) -> Result<String, String> {
    let cfg = config(c)?;
    let mut src = Source::open(&cfg.address)?;
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        if src.lines().is_ok_and(|l| l.iter().any(|l| l.starts_with("!AIVDM"))) {
            return Ok("Connected, and hearing ships.".into());
        }
    }
    Err("Connected, but no AIS heard for 30 seconds. Is the receiver running?".into())
}

// ------------------------------------------------------------------ decoding

/// The payload's bits, one per byte (AIS packs six bits in each character).
fn bits(payload: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() * 6);
    for c in payload.bytes() {
        let mut v = c.wrapping_sub(48);
        if v > 40 {
            v -= 8;
        }
        for i in (0..6).rev() {
            out.push((v >> i) & 1);
        }
    }
    out
}

fn uint(b: &[u8], start: usize, len: usize) -> Option<u64> {
    let s = b.get(start..start + len)?;
    Some(s.iter().fold(0, |acc, bit| acc << 1 | u64::from(*bit)))
}

fn int(b: &[u8], start: usize, len: usize) -> Option<i64> {
    let u = uint(b, start, len)? as i64;
    Some(if u >> (len - 1) & 1 == 1 { u - (1 << len) } else { u })
}

/// Six-bit ASCII, trailing '@' and spaces trimmed.
fn text(b: &[u8], start: usize, len: usize) -> Option<String> {
    let s: String = (0..len / 6).filter_map(|i| uint(b, start + i * 6, 6)).map(|v| char::from(if v < 32 { v as u8 + 64 } else { v as u8 })).collect();
    let s = s.trim_end_matches(['@', ' ']).trim().to_string();
    (!s.is_empty() && b.len() >= start + len).then_some(s)
}

#[derive(Debug, PartialEq)]
enum Msg {
    Position { mmsi: u32, lat: f64, lon: f64, sog: Option<f64>, cog: Option<f64>, heading: Option<f64> },
    Static { mmsi: u32, name: Option<String>, kind: Option<u8>, destination: Option<String> },
    Details { mmsi: u32, imo: Option<u32>, call: Option<String>, len: Option<u16>, beam: Option<u16> },
}

/// IMO number, call sign, and length and beam from the distances to the antenna (0: unknown).
fn details(b: &[u8], mmsi: u32, imo: Option<u32>, call: usize, dim: usize) -> Msg {
    let sum = |at: usize, len: usize| Some(uint(b, at, len)? + uint(b, at + len, len)?).filter(|v| *v > 0).map(|v| v as u16);
    Msg::Details { mmsi, imo, call: text(b, call, 42), len: sum(dim, 9), beam: sum(dim + 18, 6) }
}

fn position(b: &[u8], mmsi: u32, sog: usize, lon: usize, lat: usize, cog: usize, hdg: usize) -> Option<Msg> {
    let (x, y) = (int(b, lon, 28)? as f64 / 600_000.0, int(b, lat, 27)? as f64 / 600_000.0);
    if !(-180.0..=180.0).contains(&x) || !(-90.0..=90.0).contains(&y) {
        return None; // 181 / 91: not available
    }
    Some(Msg::Position {
        mmsi,
        lat: y,
        lon: x,
        sog: uint(b, sog, 10).filter(|v| *v < 1023).map(|v| v as f64 / 10.0),
        cog: uint(b, cog, 12).filter(|v| *v < 3600).map(|v| v as f64 / 10.0),
        heading: uint(b, hdg, 9).filter(|v| *v < 360).map(|v| v as f64),
    })
}

/// The messages that say where a ship is, or what it is.
fn decode(payload: &str) -> Vec<Msg> {
    let b = bits(payload);
    let (Some(kind), Some(mmsi)) = (uint(&b, 0, 6), uint(&b, 8, 30).map(|m| m as u32)) else { return vec![] };
    match kind {
        1..=3 => position(&b, mmsi, 50, 61, 89, 116, 128).into_iter().collect(),
        18 => position(&b, mmsi, 46, 57, 85, 112, 124).into_iter().collect(),
        19 => {
            let mut out: Vec<Msg> = position(&b, mmsi, 46, 57, 85, 112, 124).into_iter().collect();
            out.push(Msg::Static { mmsi, name: text(&b, 143, 120), kind: uint(&b, 263, 8).map(|v| v as u8), destination: None });
            out
        }
        5 => vec![
            Msg::Static { mmsi, name: text(&b, 112, 120), kind: uint(&b, 232, 8).map(|v| v as u8), destination: text(&b, 302, 120) },
            details(&b, mmsi, uint(&b, 40, 30).filter(|v| (1_000_000..10_000_000).contains(v)).map(|v| v as u32), 70, 240),
        ],
        24 => match uint(&b, 38, 2) {
            Some(0) => vec![Msg::Static { mmsi, name: text(&b, 40, 120), kind: None, destination: None }],
            Some(1) => vec![Msg::Static { mmsi, name: None, kind: uint(&b, 40, 8).map(|v| v as u8), destination: None }, details(&b, mmsi, None, 90, 132)],
            _ => vec![],
        },
        _ => vec![],
    }
}

/// Puts multi-part sentences back together. Returns whole payloads.
#[derive(Default)]
struct Assembler {
    parts: HashMap<String, Vec<Option<String>>>,
}

impl Assembler {
    fn line(&mut self, line: &str) -> Option<String> {
        let line = line.trim();
        let (body, sum) = line.strip_prefix('!')?.rsplit_once('*')?;
        let calc = body.bytes().fold(0u8, |a, c| a ^ c);
        if u8::from_str_radix(sum.get(..2)?, 16).ok()? != calc {
            return None;
        }
        let f: Vec<&str> = body.split(',').collect();
        if f.len() < 7 || !f[0].ends_with("VDM") {
            return None;
        }
        let (count, num): (usize, usize) = (f[1].parse().ok()?, f[2].parse().ok()?);
        if count == 1 {
            return Some(f[5].to_string());
        }
        if count > 9 || num == 0 || num > count {
            return None;
        }
        if self.parts.len() > 50 {
            self.parts.clear(); // lost fragments; don't keep them forever
        }
        let key = format!("{}{}", f[3], f[4]);
        let slots = self.parts.entry(key.clone()).or_insert_with(|| vec![None; count]);
        if slots.len() != count || num == 1 {
            *slots = vec![None; count];
        }
        slots[num - 1] = Some(f[5].to_string());
        if slots.iter().all(Option::is_some) {
            return self.parts.remove(&key).map(|s| s.into_iter().flatten().collect());
        }
        None
    }
}

// ------------------------------------------------------------------ ships

#[derive(Default)]
struct Ship {
    name: Option<String>,
    kind: Option<u8>,
    destination: Option<String>,
    imo: Option<u32>,
    call: Option<String>,
    len: Option<u16>,
    beam: Option<u16>,
    at: Option<(f64, f64, Option<f64>, Option<f64>, Option<f64>)>, // lat, lon, sog, cog, heading
    seen: Option<Instant>,
}

/// Distance in km and bearing in degrees from `a` to `b`.
fn distance(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let (la1, lo1, la2, lo2) = (a.0.to_radians(), a.1.to_radians(), b.0.to_radians(), b.1.to_radians());
    let h = ((la2 - la1) / 2.0).sin().powi(2) + la1.cos() * la2.cos() * ((lo2 - lo1) / 2.0).sin().powi(2);
    let d = 2.0 * 6371.0 * h.sqrt().asin();
    let y = (lo2 - lo1).sin() * la2.cos();
    let x = la1.cos() * la2.sin() - la1.sin() * la2.cos() * (lo2 - lo1).cos();
    (d, (y.atan2(x).to_degrees() + 360.0) % 360.0)
}

/// Applies a message; true if it taught us a ship's name or type.
fn apply(ships: &mut HashMap<u32, Ship>, msg: Msg, now: Instant) -> bool {
    match msg {
        Msg::Position { mmsi, lat, lon, sog, cog, heading } => {
            let s = ships.entry(mmsi).or_default();
            s.at = Some((lat, lon, sog, cog, heading));
            s.seen = Some(now);
            false
        }
        Msg::Static { mmsi, name, kind, destination } => {
            if ships.len() > 2000 && !ships.contains_key(&mmsi) {
                return false;
            }
            let s = ships.entry(mmsi).or_default();
            let news = (name.is_some() && name != s.name) || (kind.is_some() && kind != s.kind);
            s.name = name.or(s.name.take());
            s.kind = kind.or(s.kind);
            s.destination = destination.or(s.destination.take());
            news
        }
        Msg::Details { mmsi, imo, call, len, beam } => {
            if ships.len() > 2000 && !ships.contains_key(&mmsi) {
                return false;
            }
            let s = ships.entry(mmsi).or_default();
            s.imo = imo.or(s.imo);
            s.call = call.or(s.call.take());
            s.len = len.or(s.len);
            s.beam = beam.or(s.beam);
            false
        }
    }
}

fn mmsi_of(msg: &Msg) -> u32 {
    match msg {
        Msg::Position { mmsi, .. } | Msg::Static { mmsi, .. } | Msg::Details { mmsi, .. } => *mmsi,
    }
}

// ------------------------------------------------------------------ the log

/// A ship that came within the radius, kept for good in `ships.json` beside the store.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
struct Logged {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    imo: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    len: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    beam: Option<u16>,
    first: u64, // epoch seconds
    last: u64,
    passes: u32,
    near: f64, // km from home
    far: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fast: Option<f64>, // knots, top speed seen
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slow: Option<f64>, // knots, slowest seen while under way
}

type Log = HashMap<u32, Logged>;

const NEW_PASS: u64 = 3600; // unheard this long, then back: another pass

/// Notes what we now know of `mmsi` at `now`: everything if it is within the radius,
/// else only who it is, if it was ever logged.
fn log(log: &mut Log, ships: &HashMap<u32, Ship>, mmsi: u32, cfg: &Config, now: u64) {
    let Some(s) = ships.get(&mmsi) else { return };
    let inside = s.at.map(|(lat, lon, sog, ..)| (distance(cfg.home, (lat, lon)).0, sog)).filter(|(d, _)| *d <= cfg.radius);
    let l = match (inside, log.get_mut(&mmsi)) {
        (None, None) => return,
        (None, Some(l)) => l,
        (Some((d, sog)), _) => {
            let l = log.entry(mmsi).or_insert_with(|| Logged { first: now, last: now, passes: 1, near: d, far: d, ..Default::default() });
            if now.saturating_sub(l.last) > NEW_PASS {
                l.passes += 1;
            }
            l.last = now;
            l.near = l.near.min(d);
            l.far = l.far.max(d);
            // 0.5: not drifting at anchor; over 60: a bad reading.
            if let Some(v) = sog.filter(|v| (0.5..=60.0).contains(v)) {
                l.fast = Some(l.fast.map_or(v, |f| f.max(v)));
                l.slow = Some(l.slow.map_or(v, |f| f.min(v)));
            }
            l
        }
    };
    l.name = s.name.clone().or(l.name.take());
    l.kind = s.kind.or(l.kind);
    l.dest = s.destination.clone().or(l.dest.take());
    l.imo = s.imo.or(l.imo);
    l.call = s.call.clone().or(l.call.take());
    l.len = s.len.or(l.len);
    l.beam = s.beam.or(l.beam);
}

// shortcut: one file for every AIS integration, so two receivers would share a log; key it by integration if anyone runs two.
fn log_file() -> PathBuf {
    PathBuf::from(std::env::var("OLDPAD_DATA_DIR").unwrap_or_else(|_| "data".into())).join("ships.json")
}

/// A damaged file is put aside, not overwritten: it holds every ship ever seen.
fn open_log(file: &std::path::Path) -> Log {
    let Ok(bytes) = std::fs::read(file) else { return Log::new() };
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        eprintln!("ais: could not read {}, keeping it as .bad and starting a new log: {e}", file.display());
        let _ = std::fs::rename(file, file.with_extension("json.bad"));
        Log::new()
    })
}

fn save_log(file: &std::path::Path, log: &Log) {
    if let Err(e) = serde_json::to_vec(log).map_err(std::io::Error::other).and_then(|b| crate::util::write_private(file, &b)) {
        eprintln!("ais: could not save {}: {e}", file.display());
    }
}

/// Ships only say their name every six minutes; remember the ones heard, so a restart
/// doesn't leave the screen full of numbers. The most recently seen 500 (about 15 kB),
/// saved two minutes after a new one is heard.
fn names(ships: &HashMap<u32, Ship>) -> Value {
    let mut known: Vec<(&u32, &Ship)> = ships.iter().filter(|(_, s)| s.name.is_some() || s.kind.is_some()).collect();
    known.sort_by_key(|(_, s)| std::cmp::Reverse(s.seen));
    Value::Object(known.into_iter().take(500).map(|(m, s)| (m.to_string(), json!([s.name, s.kind]))).collect())
}

fn remembered(c: &Map<String, Value>) -> HashMap<u32, Ship> {
    let Some(map) = c.get("_names").and_then(Value::as_object) else { return HashMap::new() };
    map.iter()
        .filter_map(|(m, v)| Some((m.parse().ok()?, Ship { name: v[0].as_str().map(str::to_string), kind: v[1].as_u64().map(|k| k as u8), ..Default::default() })))
        .collect()
}

/// The nearest ships within the radius, as the screen gets them.
fn nearby(ships: &mut HashMap<u32, Ship>, cfg: &Config, now: Instant) -> Vec<Value> {
    ships.retain(|_, s| s.seen.is_none_or(|t| now.duration_since(t) < cfg.forget));
    let mut list: Vec<(f64, Value)> = ships
        .iter()
        .filter_map(|(mmsi, s)| {
            let (lat, lon, sog, cog, heading) = s.at?;
            let (d, brg) = distance(cfg.home, (lat, lon));
            (d <= cfg.radius).then(|| {
                let r1 = |v: f64| (v * 10.0).round() / 10.0;
                (d, json!({
                    "mmsi": mmsi, "name": s.name, "type": s.kind, "dest": s.destination,
                    "km": r1(d), "brg": brg.round(), "lat": (lat * 1e5).round() / 1e5, "lon": (lon * 1e5).round() / 1e5, "kn": sog.map(r1), "cog": cog.map(f64::round), "hdg": heading,
                    "age": s.seen.map(|t| now.duration_since(t).as_secs() / 60 * 60),
                }))
            })
        })
        .collect();
    list.sort_by(|a, b| a.0.total_cmp(&b.0));
    list.into_iter().take(SHOWN).map(|(_, v)| v).collect()
}

fn entity(list: &[Value], cfg: &Config) -> Entity {
    Entity {
        id: "ships".into(),
        name: "Ships nearby".into(),
        zone: String::new(),
        class: "ais".into(),
        capabilities: BTreeMap::from([
            ("ships".to_string(), Capability::new(json!(list), false)),
            ("radius".to_string(), Capability { units: Some("km".into()), ..Capability::new(json!(cfg.radius), false) }),
            ("home".to_string(), Capability::new(json!([cfg.home.0, cfg.home.1]), false)),
            ("history".to_string(), Capability::new(Value::Null, false)), // the log

        ]),
    }
}

struct Ais {
    entity: Arc<Mutex<Entity>>,
    log: Arc<Mutex<Log>>,
    stopped: Arc<AtomicBool>,
    home: (f64, f64),
    radius: f64,
}

// ------------------------------------------------------------------ map tiles

/// Kartverket's open maps (CC BY 4.0): the nautical chart as tiles, and Norges grunnkart
/// (calm on land) from their map server, cut to the same tiles.
const LAYERS: [&str; 2] = ["sjokartraster", "grunnkart"];

/// Web Mercator tile coordinates (fractional) of a place at zoom `z`.
fn tile_of((lat, lon): (f64, f64), z: u32) -> (f64, f64) {
    let n = f64::from(1u32 << z);
    let lat = lat.to_radians();
    ((lon + 180.0) / 360.0 * n, (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0 * n)
}

/// `layer-z-y-x` → where to get the tile, if it is one the map around home would show.
/// Anything else is refused: this is not an open map proxy.
fn tile_url(key: &str, home: (f64, f64), radius_km: f64) -> Option<(&'static str, String)> {
    let mut p = key.splitn(4, '-');
    let (layer, z, y, x) = (p.next()?, p.next()?.parse::<u32>().ok()?, p.next()?.parse::<u32>().ok()?, p.next()?.parse::<u32>().ok()?);
    if !LAYERS.contains(&layer) || !(6..=15).contains(&z) {
        return None;
    }
    let (hx, hy) = tile_of(home, z);
    let tile_km = 40_075.0 * home.0.to_radians().cos() / f64::from(1u32 << z);
    let reach = (radius_km * 3.0 / tile_km).ceil() + 2.0;
    if (f64::from(x) - hx).abs() > reach || (f64::from(y) - hy).abs() > reach {
        return None;
    }
    if layer == "grunnkart" {
        // The tile's corners in Web Mercator metres.
        let size = 40_075_016.685_578_5 / f64::from(1u32 << z);
        let (x0, y1) = (-20_037_508.342_789_2 + f64::from(x) * size, 20_037_508.342_789_2 - f64::from(y) * size);
        let bbox = format!("{x0:.2},{:.2},{:.2},{y1:.2}", y1 - size, x0 + size);
        return Some(("https://wms.geonorge.no", format!("/skwms1/wms.norges_grunnkart?SERVICE=WMS&REQUEST=GetMap&VERSION=1.3.0&LAYERS=Norges_grunnkart&STYLES=&FORMAT=image/png&CRS=EPSG:3857&BBOX={bbox}&WIDTH=256&HEIGHT=256")));
    }
    Some(("https://cache.kartverket.no", format!("/v1/wmts/1.0.0/{layer}/default/webmercator/{z}/{y}/{x}.png")))
}

fn start(c: &Map<String, Value>, sink: Sink) -> Result<Box<dyn Instance>, String> {
    let cfg = config(c)?;
    let (cfg_home, cfg_radius) = (cfg.home, cfg.radius);
    let entity = Arc::new(Mutex::new(entity(&[], &cfg)));
    let stopped = Arc::new(AtomicBool::new(false));
    let file = log_file();
    let log = Arc::new(Mutex::new(open_log(&file)));
    let (ent, stop, known, lg) = (entity.clone(), stopped.clone(), remembered(c), log.clone());
    std::thread::spawn(move || run(&cfg, known, &ent, &lg, &file, &sink, &stop));
    Ok(Box::new(Ais { entity, log, stopped, home: cfg_home, radius: cfg_radius }))
}

/// Reads the stream for as long as it lasts, then reconnects; publishes every 10 s.
fn run(cfg: &Config, mut ships: HashMap<u32, Ship>, entity: &Mutex<Entity>, logged: &Mutex<Log>, file: &std::path::Path, sink: &Sink, stopped: &AtomicBool) {
    let (mut learned, mut saved) = (false, Instant::now());
    let (mut log_dirty, mut log_saved) = (false, Instant::now());
    let mut asm = Assembler::default();
    let mut backoff = Duration::from_secs(2);
    let mut published = Instant::now();
    while !stopped.load(Ordering::Relaxed) {
        let mut src = match Source::open(&cfg.address) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("ais: {e}");
                sink(Event::Healthy(false));
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        eprintln!("ais: connected to {}", cfg.address);
        let mut heard = Instant::now();
        while !stopped.load(Ordering::Relaxed) {
            match src.lines() {
                Ok(lines) => {
                    heard = Instant::now();
                    backoff = Duration::from_secs(2);
                    sink(Event::Healthy(true));
                    let now = crate::util::now();
                    for msg in lines.iter().filter_map(|l| asm.line(l)).flat_map(|p| decode(&p)) {
                        let mmsi = mmsi_of(&msg);
                        learned |= apply(&mut ships, msg, heard);
                        log(&mut logged.lock().unwrap(), &ships, mmsi, cfg, now);
                        log_dirty = true;
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    // A quiet sea is normal for a while; a silent socket for 10 minutes is not.
                    if heard.elapsed() > Duration::from_secs(600) {
                        eprintln!("ais: nothing heard for 10 minutes, reconnecting");
                        sink(Event::Healthy(false));
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("ais: {e}");
                    sink(Event::Healthy(false));
                    break;
                }
            }
            // Soon, so a restart (a deploy, a power cut) loses little; at most every 2 minutes.
            if learned && saved.elapsed() >= Duration::from_secs(120) {
                (learned, saved) = (false, Instant::now());
                sink(Event::Remember { key: "_names".into(), value: names(&ships) });
            }
            if log_dirty && log_saved.elapsed() >= Duration::from_secs(120) {
                (log_dirty, log_saved) = (false, Instant::now());
                save_log(file, &logged.lock().unwrap());
            }
            if published.elapsed() >= Duration::from_secs(10) {
                published = Instant::now();
                let list = json!(nearby(&mut ships, cfg, published));
                let mut e = entity.lock().unwrap();
                let c = e.capabilities.get_mut("ships").unwrap();
                if c.value != list {
                    c.value = list.clone();
                    drop(e);
                    sink(Event::Changed { entity: "ships".into(), capability: "ships".into(), value: list });
                }
            }
        }
        if !stopped.load(Ordering::Relaxed) {
            std::thread::sleep(backoff);
        }
    }
    if learned {
        sink(Event::Remember { key: "_names".into(), value: names(&ships) }); // stopped or restarted from the admin
    }
    if log_dirty {
        save_log(file, &logged.lock().unwrap());
    }
}

impl Instance for Ais {
    fn entities(&self) -> Vec<Entity> {
        vec![self.entity.lock().unwrap().clone()]
    }

    fn set(&self, _: &str, _: &str, _: &Value) -> Result<(), String> {
        Err("ships can only be watched".into())
    }

    /// The log: `{mmsi: {name, type, first, last, passes, near, far, fast, …}}`.
    fn history(&self, _: &str) -> Result<Value, String> {
        Ok(json!(*self.log.lock().unwrap()))
    }

    fn image(&self, key: &str) -> Result<(String, Vec<u8>), String> {
        let (base, path) = tile_url(key, self.home, self.radius).ok_or("not a map tile near home")?;
        let res = crate::client::request(base, "GET", &path, &[], None)?;
        if res.status != 200 {
            return Err(format!("Kartverket answered HTTP {}", res.status));
        }
        Ok(("image/png".into(), res.body))
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_positions_and_names() {
        // Well-known samples from the AIS decoding literature (gpsd's test set).
        let mut asm = Assembler::default();
        let p = asm.line("!AIVDM,1,1,,B,177KQJ5000G?tO`K>RA1wUbN0TKH,0*5C\r\n").unwrap();
        match &decode(&p)[..] {
            [Msg::Position { mmsi, lat, lon, sog, cog, heading }] => {
                assert_eq!(*mmsi, 477553000);
                assert!((lat - 47.5828).abs() < 0.001 && (lon + 122.3458).abs() < 0.001, "{lat} {lon}");
                assert_eq!((*sog, *cog, *heading), (Some(0.0), Some(51.0), Some(181.0)));
            }
            other => panic!("{other:?}"),
        }
        assert!(asm.line("!AIVDM,1,1,,B,177KQJ5000G?tO`K>RA1wUbN0TKH,0*5D").is_none(), "bad checksum");

        // Type 5 in two parts: name, type and destination.
        assert!(asm.line("!AIVDM,2,1,1,A,55?MbV02;H;s<HtKR20EHE:0@T4@Dn2222222216L961O5Gf0NSQEp6ClRp8,0*1C").is_none());
        let p = asm.line("!AIVDM,2,2,1,A,88888888880,2*25").unwrap();
        assert_eq!(decode(&p), vec![
            Msg::Static { mmsi: 351759000, name: Some("EVER DIADEM".into()), kind: Some(70), destination: Some("NEW YORK".into()) },
            Msg::Details { mmsi: 351759000, imo: Some(9134270), call: Some("3FOF8".into()), len: Some(295), beam: Some(32) },
        ]);

        // Class B position.
        let p = asm.line("!AIVDM,1,1,,A,B52K>;h00Fc>jpUlNV@ikwpUoP06,0*4C").unwrap();
        assert!(matches!(decode(&p)[..], [Msg::Position { mmsi: 338087471, .. }]));
    }

    #[test]
    fn listens_for_udp() {
        let mut src = Source::open("udp:0").unwrap(); // any free port
        let Source::Udp(s, _) = &src else { panic!("expected UDP") };
        let port = s.local_addr().unwrap().port();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.send_to(b"!AIVDM,1,1,,B,177KQJ5000G?tO`K>RA1wUbN0TKH,0*5C\r\n!AIVDM,1,1,,A,B52K>;h00Fc>jpUlNV@ikwpUoP06,0*4C\r\n", ("127.0.0.1", port)).unwrap();
        assert_eq!(src.lines().unwrap().len(), 2, "two sentences in one datagram");
        assert!(config(json!({"address": "udp:2948", "latitude": 59.9, "longitude": 10.7}).as_object().unwrap()).is_ok());
        assert!(config(json!({"address": "udp:x", "latitude": 59.9, "longitude": 10.7}).as_object().unwrap()).is_err());
    }

    #[test]
    fn serves_only_map_tiles_near_home() {
        let home = (59.91, 10.75); // Oslo
        let (x, y) = tile_of(home, 11);
        assert_eq!((x as u32, y as u32), (1085, 595));
        let (x, y) = (x as u32, y as u32);
        assert_eq!(tile_url(&format!("sjokartraster-11-{y}-{x}"), home, 25.0).map(|u| u.1), Some(format!("/v1/wmts/1.0.0/sjokartraster/default/webmercator/11/{y}/{x}.png")));
        let wms = tile_url(&format!("grunnkart-11-{y}-{x}"), home, 25.0).unwrap().1;
        assert!(wms.contains("BBOX=1193640.63,8375052.32,1213208.51,8394620.19&"), "{wms}");
        assert!(tile_url(&format!("sjokartraster-11-{y}-{}", x + 200), home, 25.0).is_none(), "far away");
        assert!(tile_url(&format!("osm-11-{y}-{x}"), home, 25.0).is_none(), "unknown layer");
        assert!(tile_url("grunnkart-18-0-0", home, 25.0).is_none(), "zoom out of range");
        assert!(tile_url(&format!("grunnkart-11-{y}-{x}/../x"), home, 25.0).is_none());
    }

    #[test]
    fn keeps_the_nearest_within_the_radius() {
        let cfg = Config { address: String::new(), home: (59.0, 10.0), radius: 20.0, forget: Duration::from_secs(20 * 60) };
        let now = Instant::now();
        let mut ships = HashMap::new();
        apply(&mut ships, Msg::Position { mmsi: 1, lat: 59.1, lon: 10.0, sog: Some(12.0), cog: Some(90.0), heading: None }, now);
        apply(&mut ships, Msg::Position { mmsi: 2, lat: 59.05, lon: 10.0, sog: None, cog: None, heading: None }, now);
        apply(&mut ships, Msg::Position { mmsi: 3, lat: 60.0, lon: 10.0, sog: None, cog: None, heading: None }, now); // 111 km off
        apply(&mut ships, Msg::Static { mmsi: 1, name: Some("COLOR FANTASY".into()), kind: Some(60), destination: None }, now);
        let list = nearby(&mut ships, &cfg, now);
        let mut again = remembered(&Map::from_iter([("_names".to_string(), names(&ships))]));
        assert_eq!(again.remove(&1).and_then(|s| s.name).as_deref(), Some("COLOR FANTASY"), "names survive a restart");
        assert_eq!(list.iter().map(|s| s["mmsi"].as_u64().unwrap()).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!((list[1]["name"].as_str(), list[1]["km"].as_f64(), list[1]["brg"].as_f64()), (Some("COLOR FANTASY"), Some(11.1), Some(0.0)));
        let later = now + cfg.forget;
        assert!(nearby(&mut ships, &cfg, later).is_empty(), "forgotten when silent");
    }

    #[test]
    fn logs_every_pass_within_the_radius() {
        let cfg = Config { address: String::new(), home: (59.0, 10.0), radius: 20.0, forget: Duration::from_secs(20 * 60) };
        let (mut ships, mut l, now) = (HashMap::new(), Log::new(), Instant::now());
        let hear = |ships: &mut HashMap<u32, Ship>, l: &mut Log, msg: Msg, t: u64| {
            let m = mmsi_of(&msg);
            apply(ships, msg, now);
            log(l, ships, m, &cfg, t);
        };
        hear(&mut ships, &mut l, Msg::Static { mmsi: 1, name: Some("COLOR FANTASY".into()), kind: Some(60), destination: None }, 0);
        assert!(l.is_empty(), "a name alone, from afar, is not a pass");
        hear(&mut ships, &mut l, Msg::Position { mmsi: 1, lat: 59.1, lon: 10.0, sog: Some(12.0), cog: None, heading: None }, 100);
        hear(&mut ships, &mut l, Msg::Position { mmsi: 1, lat: 59.05, lon: 10.0, sog: Some(102.2), cog: None, heading: None }, 200);
        hear(&mut ships, &mut l, Msg::Position { mmsi: 1, lat: 59.1, lon: 10.0, sog: Some(3.0), cog: None, heading: None }, 200 + NEW_PASS + 1);
        hear(&mut ships, &mut l, Msg::Position { mmsi: 2, lat: 60.0, lon: 10.0, sog: Some(5.0), cog: None, heading: None }, 300); // 111 km off
        let s = &l[&1];
        assert_eq!((s.name.as_deref(), s.kind, s.first, s.passes, s.fast, s.slow), (Some("COLOR FANTASY"), Some(60), 100, 2, Some(12.0), Some(3.0)));
        assert_eq!(((s.near * 10.0).round(), (s.far * 10.0).round()), (56.0, 111.0));
        assert!(!l.contains_key(&2), "outside the radius");
        let back: Log = serde_json::from_value(json!(l)).unwrap();
        assert_eq!(back, l, "survives a restart");
    }
}
