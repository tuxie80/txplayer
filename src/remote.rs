//! 100% Local LAN Remote Control HTTP Server (zero external crates, opt-in).
//!
//! Binds on `0.0.0.0:<port>` when enabled by the user so any phone or tablet on the same Wi-Fi
//! can inspect the live Signal Path, control transport/volume/seek/DSP A-B, and play library tracks.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use serde::Serialize;

#[derive(Debug, Clone, Serialize, Default)]
pub struct RemoteTrackSummary {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub format: String,
    pub dr: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RemoteOutputOption {
    /// `None` = System Default; `Some("...")` = local device name or `lan://...` URI.
    pub id: Option<String>,
    pub label: String,
    pub active: bool,
    pub is_lan: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RemoteSnapshot {
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: f32,
    pub dsp_active: bool,
    pub dsp_summary: String,
    pub signal_path: String,
    pub current: Option<RemoteTrackSummary>,
    pub queue: Vec<RemoteTrackSummary>,
    pub catalog_sample: Vec<RemoteTrackSummary>,
    pub outputs: Vec<RemoteOutputOption>,
    pub web_sink_active: bool,
    pub stream_gen: u64,
    pub has_cover: bool,
    pub meta_gen: u64,
}

#[derive(Debug, Clone)]
pub enum RemoteCommand {
    TogglePlayback,
    Next,
    Prev,
    Seek(f64),
    SetVolume(f32),
    ToggleDspAb,
    PlayTrackId(u64),
    SelectDevice(Option<String>),
    RefreshLanDevices,
}

pub struct LanRemoteServer {
    running: Arc<AtomicBool>,
    snapshot: Arc<Mutex<RemoteSnapshot>>,
    egui_ctx: Arc<Mutex<Option<eframe::egui::Context>>>,
    pub rx: Receiver<RemoteCommand>,
    tx: Sender<RemoteCommand>,
    pub port: u16,
    pub lan_url: Option<String>,
    pub last_error: Option<String>,
}

impl LanRemoteServer {
    pub fn new() -> Self {
        let (tx, rx) = unbounded();
        Self {
            running: Arc::new(AtomicBool::new(false)),
            snapshot: Arc::new(Mutex::new(RemoteSnapshot::default())),
            egui_ctx: Arc::new(Mutex::new(None)),
            rx,
            tx,
            port: 7878,
            lan_url: None,
            last_error: None,
        }
    }

    pub fn attach_egui_ctx(&self, ctx: eframe::egui::Context) {
        if let Ok(mut guard) = self.egui_ctx.lock() {
            *guard = Some(ctx);
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn update_snapshot(&self, snap: RemoteSnapshot) {
        if let Ok(mut guard) = self.snapshot.try_lock() {
            *guard = snap;
        }
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        self.lan_url = None;
        crate::lan_audio::LanDeviceRegistry::global().set_web_sink_available(false, None);
    }

    pub fn start(&mut self, port: u16) {
        self.stop();
        let port = port.clamp(1024, 65535);
        self.port = port;
        let listener = match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => l,
            Err(e) => {
                self.last_error = Some(format!("Port {port} unavailable: {e}"));
                return;
            }
        };
        let _ = listener.set_nonblocking(true);
        self.last_error = None;
        let ip = crate::lan_audio::effective_lan_ip();
        let url = format!("http://{ip}:{port}");
        self.lan_url = Some(url.clone());
        crate::lan_audio::LanDeviceRegistry::global().set_web_sink_available(true, Some(&url));

        let flag = Arc::new(AtomicBool::new(true));
        self.running = flag.clone();
        let snap = self.snapshot.clone();
        let tx = self.tx.clone();
        let egui_ctx = Arc::clone(&self.egui_ctx);

        thread::Builder::new()
            .name("txplayer-lan-remote".into())
            .spawn(move || {
                while flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let snap_c = Arc::clone(&snap);
                            let tx_c = tx.clone();
                            let ctx_c = Arc::clone(&egui_ctx);
                            let _ = thread::Builder::new()
                                .name("txplayer-lan-client".into())
                                .spawn(move || {
                                    handle_http_client(stream, &snap_c, &tx_c, &ctx_c);
                                });
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(35));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .ok();
    }
}

/// Detects the machine's active LAN IPv4 without sending any external packets.
pub fn detect_lan_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:80").ok()?;
    let addr = sock.local_addr().ok()?;
    Some(addr.ip().to_string())
}

fn parse_query_param(target: &str, key: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(url_decode(v));
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn dispatch_remote_request(
    request_line: &str,
    snap: &RemoteSnapshot,
    tx: &Sender<RemoteCommand>,
) -> (&'static str, &'static str, String) {
    let mut parts = request_line.split_whitespace();
    let _method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");

    match path {
        "/" | "/index.html" => ("200 OK", "text/html; charset=utf-8", REMOTE_UI_HTML.to_string()),
        "/api/status" => {
            let json = serde_json::to_string(snap).unwrap_or_else(|_| "{}".into());
            ("200 OK", "application/json", json)
        }
        "/api/search" => {
            let q = parse_query_param(target, "q")
                .unwrap_or_default()
                .to_lowercase();
            let hits: Vec<&RemoteTrackSummary> = snap
                .catalog_sample
                .iter()
                .filter(|t| {
                    q.is_empty()
                        || t.title.to_lowercase().contains(&q)
                        || t.artist.to_lowercase().contains(&q)
                        || t.album.to_lowercase().contains(&q)
                })
                .take(40)
                .collect();
            let json = serde_json::to_string(&hits).unwrap_or_else(|_| "[]".into());
            ("200 OK", "application/json", json)
        }
        "/api/cmd" => {
            let act = parse_query_param(target, "action").unwrap_or_default();
            let val = parse_query_param(target, "val").unwrap_or_default();
            let ok = match act.as_str() {
                "toggle" | "play" | "pause" => tx.send(RemoteCommand::TogglePlayback).is_ok(),
                "next" => tx.send(RemoteCommand::Next).is_ok(),
                "prev" => tx.send(RemoteCommand::Prev).is_ok(),
                "dsp_ab" => tx.send(RemoteCommand::ToggleDspAb).is_ok(),
                "vol" => val
                    .parse::<f32>()
                    .ok()
                    .map(|v| tx.send(RemoteCommand::SetVolume(v.clamp(0.0, 1.0))).is_ok())
                    .unwrap_or(false),
                "seek" => val
                    .parse::<f64>()
                    .ok()
                    .map(|s| tx.send(RemoteCommand::Seek(s.max(0.0))).is_ok())
                    .unwrap_or(false),
                "play_id" => val
                    .parse::<u64>()
                    .ok()
                    .map(|id| tx.send(RemoteCommand::PlayTrackId(id)).is_ok())
                    .unwrap_or(false),
                "output" => {
                    let target = if val.is_empty() || val == "__default__" {
                        None
                    } else {
                        Some(val)
                    };
                    tx.send(RemoteCommand::SelectDevice(target)).is_ok()
                }
                "refresh_lan" => tx.send(RemoteCommand::RefreshLanDevices).is_ok(),
                _ => false,
            };
            (
                if ok { "200 OK" } else { "400 Bad Request" },
                "application/json",
                format!("{{\"ok\":{ok}}}"),
            )
        }
        _ => ("404 Not Found", "text/plain", "Not Found".into()),
    }
}

fn handle_http_client(
    mut stream: TcpStream,
    snapshot: &Arc<Mutex<RemoteSnapshot>>,
    tx: &Sender<RemoteCommand>,
    egui_ctx: &Arc<Mutex<Option<eframe::egui::Context>>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(900)));
    let mut buf = [0u8; 2048];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let line = req.lines().next().unwrap_or("GET / HTTP/1.1");
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");

    if path == "/api/stream.wav" {
        let head_only = method.eq_ignore_ascii_case("HEAD");
        let hub = crate::lan_audio::LiveAudioHub::web_sink();
        crate::lan_audio::serve_live_wav_http_client(&mut stream, &hub, head_only, false);
        return;
    }
    if path == "/api/cover.jpg" {
        if let Some(jpeg) = crate::lan_audio::LiveMetaHub::global().cover_jpeg() {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                jpeg.len()
            );
            if stream.write_all(hdr.as_bytes()).is_ok() && !method.eq_ignore_ascii_case("HEAD") {
                let _ = stream.write_all(&jpeg);
            }
        } else {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        return;
    }

    let snap = snapshot
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let (status, ctype, body) = dispatch_remote_request(line, &snap, tx);
    if path == "/api/cmd"
        && status == "200 OK"
        && let Ok(guard) = egui_ctx.lock()
        && let Some(ctx) = guard.as_ref()
    {
        ctx.request_repaint();
    }
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

const REMOTE_UI_HTML: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1">
<title>TxPlayer LAN Remote</title>
<style>
:root{--bg:#0b1114;--card:#10191f;--brd:#1d2b35;--tx:#e8edf2;--mut:#8d97a1;--acc:#2dd4bf;--gold:#e6b85c}
*{box-sizing:border-box}body{margin:0;padding:18px;background:var(--bg);color:var(--tx);font:15px/1.45 -apple-system,BlinkMacSystemFont,sans-serif;max-width:520px;margin-inline:auto}
.top{display:flex;justify-content:space-between;align-items:center;margin-bottom:14px}
.brand{font-weight:700;letter-spacing:.02em}.badge{font:600 11px ui-monospace,monospace;color:var(--gold);border:1px solid rgba(230,184,92,.4);background:rgba(230,184,92,.12);padding:2px 8px;border-radius:99px}
.card{background:var(--card);border:1px solid var(--brd);border-radius:12px;padding:16px;margin-bottom:12px}
.title{font-size:18px;font-weight:700;margin:0 0 2px}.sub{color:var(--mut);font-size:13px;margin:0 0 8px}
.sig{font:11.5px ui-monospace,monospace;color:var(--acc);padding:5px 8px;background:rgba(45,212,191,.1);border:1px solid rgba(45,212,191,.28);border-radius:7px;margin-bottom:12px}
.ctrls{display:flex;gap:8px;justify-content:center;margin:10px 0}
button{background:#15222b;color:var(--tx);border:1px solid var(--brd);border-radius:9px;padding:10px 16px;font-size:15px;font-weight:600;cursor:pointer}
button.pri{background:var(--acc);color:#041614;border-color:var(--acc);min-width:110px}
input[type=range]{width:100%;accent-color:var(--acc)}
.row{display:flex;justify-content:space-between;font:11.5px ui-monospace,monospace;color:var(--mut)}
.search{width:100%;padding:9px 12px;border-radius:8px;border:1px solid var(--brd);background:var(--bg);color:var(--tx);margin-bottom:8px}
.item{padding:8px 6px;border-bottom:1px solid var(--brd);cursor:pointer;display:flex;justify-content:space-between;gap:8px;align-items:center}
.item:last-child{border:none}.item small{color:var(--mut);display:block;font-size:12px}.fmt{font:10.5px ui-monospace,monospace;color:var(--gold);white-space:nowrap}
</style></head><body>
<div class="top"><span class="brand">TxPlayer · LAN Remote</span><span class="badge">LOCAL WI-FI</span></div>
<div class="card">
  <div style="display:flex;gap:12px;align-items:center;margin-bottom:10px">
    <img id="cov" style="width:64px;height:64px;border-radius:8px;object-fit:cover;border:1px solid var(--brd);display:none" alt="">
    <div style="min-width:0;flex:1">
      <div class="title" id="t">Not Playing</div>
      <div class="sub" id="a">—</div>
    </div>
  </div>
  <div class="sig" id="s">Signal Path: Standby</div>
  <input id="seek" type="range" min="0" max="100" value="0">
  <div class="row"><span id="pos">0:00</span><span id="dur">0:00</span></div>
  <div class="ctrls">
    <button onclick="cmd('prev')">⏮</button>
    <button class="pri" id="pp" onclick="cmd('toggle')">Play</button>
    <button onclick="cmd('next')">⏭</button>
    <button id="dsp" onclick="cmd('dsp_ab')">DSP A/B</button>
  </div>
  <div class="row"><span>Volume</span><span id="vl">100%</span></div>
  <input id="vol" type="range" min="0" max="100" value="100">
</div>
<div class="card">
  <div class="row" style="margin-bottom:6px"><span>OUTPUT SPEAKER (LOCAL &amp; LAN)</span><a href="#" onclick="cmd('refresh_lan');return false" style="color:var(--acc);text-decoration:none">Refresh LAN</a></div>
  <select id="out" class="search" onchange="switchOut(this.value)"></select>
  <div class="ctrls" style="margin:4px 0 0">
    <button id="listen" onclick="toggleWebSink()" style="width:100%">🔊 Play Audio on This Device (Web Sink)</button>
  </div>
  <audio id="aud" preload="none" style="display:none"></audio>
</div>
<div class="card">
  <input class="search" id="q" placeholder="Search library tracks…" oninput="doSearch()">
  <div id="list"></div>
</div>
<script>
const $=id=>document.getElementById(id);
const fmt=s=>{s=Math.max(0,Math.floor(s||0));return Math.floor(s/60)+':'+String(s%60).padStart(2,'0')};
let busy=false, listening=false, lastGen=0, lastMetaGen=0, outSig='';
async function cmd(a,v){await fetch('/api/cmd?action='+a+(v!==undefined?'&val='+encodeURIComponent(v):''),{method:'POST'});poll();}
function switchOut(v){cmd('output',v);}
async function toggleWebSink(){
  const aud=$('aud');
  if(!listening){
    listening=true;
    await cmd('output','lan://websink/remote');
    aud.src='/api/stream.wav?t='+Date.now();
    try{await aud.play();}catch(_){}
    $('listen').textContent='⏹ Stop Listening on This Device';
    $('listen').className='pri';
  }else{
    listening=false;
    aud.pause(); aud.removeAttribute('src'); aud.load();
    await cmd('output','__default__');
    $('listen').textContent='🔊 Play Audio on This Device (Web Sink)';
    $('listen').className='';
  }
}
$('vol').addEventListener('change',e=>cmd('vol',(e.target.value/100).toFixed(2)));
$('seek').addEventListener('change',e=>cmd('seek',e.target.value));
async function doSearch(){
  const r=await fetch('/api/search?q='+encodeURIComponent($('q').value));
  const items=await r.json();
  $('list').innerHTML=items.slice(0,20).map(x=>`<div class="item" onclick="cmd('play_id',${x.id})"><div><strong>${x.title}</strong><small>${x.artist} · ${x.album}</small></div><span class="fmt">${x.format}${x.dr?' · DR'+x.dr:''}</span></div>`).join('');
}
async function poll(){
  if(busy)return; busy=true;
  try{
    const r=await fetch('/api/status'); const d=await r.json();
    $('t').textContent=d.current?d.current.title:'Standby';
    $('a').textContent=d.current?(d.current.artist+' · '+d.current.album):'Select a track below';
    if(d.has_cover){
      if(d.meta_gen!==lastMetaGen){lastMetaGen=d.meta_gen;$('cov').src='/api/cover.jpg?m='+d.meta_gen;}
      $('cov').style.display='block';
    }else{$('cov').style.display='none';}
    $('s').textContent=d.signal_path||('DSP: '+d.dsp_summary);
    $('pp').textContent=d.playing?'Pause':'Play';
    $('dsp').textContent=d.dsp_active?'DSP: ON':'DSP: OFF';
    $('seek').max=Math.max(1,Math.floor(d.duration||1)); $('seek').value=Math.floor(d.position||0);
    $('pos').textContent=fmt(d.position); $('dur').textContent=fmt(d.duration);
    $('vol').value=Math.round((d.volume||0)*100); $('vl').textContent=$('vol').value+'%';
    if(Array.isArray(d.outputs)){
      const sig=JSON.stringify(d.outputs);
      if(sig!==outSig){
        outSig=sig;
        $('out').innerHTML=d.outputs.map(o=>`<option value="${o.id===null?'__default__':o.id.replace(/"/g,'&quot;')}"${o.active?' selected':''}>${o.is_lan?'📡 ':''}${o.label}</option>`).join('');
      }
    }
    if(listening && d.stream_gen && d.stream_gen!==lastGen){
      lastGen=d.stream_gen;
      const aud=$('aud');
      aud.src='/api/stream.wav?g='+d.stream_gen+'&t='+Date.now();
      aud.play().catch(()=>{});
    }
  }catch(_){}
  busy=false;
}
poll(); doSearch(); setInterval(poll, 1200);
</script></body></html>"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_http_dispatcher_serves_status_search_and_commands() {
        let (tx, rx) = unbounded();
        let snap = RemoteSnapshot {
            playing: true,
            position: 42.0,
            duration: 210.0,
            volume: 0.85,
            dsp_active: true,
            dsp_summary: "EQ (Classical)".into(),
            signal_path: "FLAC 24/96 · Exclusive".into(),
            current: Some(RemoteTrackSummary {
                id: 1,
                title: "Moonlight Sonata".into(),
                artist: "Maurizio Pollini".into(),
                album: "Beethoven Sonatas".into(),
                format: "FLAC · 24/96".into(),
                dr: Some(14),
            }),
            queue: Vec::new(),
            catalog_sample: vec![RemoteTrackSummary {
                id: 1,
                title: "Moonlight Sonata".into(),
                artist: "Maurizio Pollini".into(),
                album: "Beethoven Sonatas".into(),
                format: "FLAC · 24/96".into(),
                dr: Some(14),
            }],
            outputs: vec![RemoteOutputOption {
                id: Some("lan://txlink/192.168.1.50:7880".into()),
                label: "Klipsch R-41PM [TxLink]".into(),
                active: true,
                is_lan: true,
            }],
            web_sink_active: false,
            stream_gen: 1,
            has_cover: false,
            meta_gen: 1,
        };

        let (st, ct, body) = dispatch_remote_request("GET /api/status HTTP/1.1", &snap, &tx);
        assert_eq!(st, "200 OK");
        assert_eq!(ct, "application/json");
        assert!(body.contains("Moonlight Sonata"));

        let (st2, _, body2) =
            dispatch_remote_request("GET /api/search?q=pollini HTTP/1.1", &snap, &tx);
        assert_eq!(st2, "200 OK");
        assert!(body2.contains("Beethoven Sonatas"));

        let (st3, _, _) =
            dispatch_remote_request("POST /api/cmd?action=dsp_ab HTTP/1.1", &snap, &tx);
        assert_eq!(st3, "200 OK");
        assert!(matches!(rx.try_recv(), Ok(RemoteCommand::ToggleDspAb)));

        let (st4, _, _) =
            dispatch_remote_request("POST /api/cmd?action=vol&val=0.65 HTTP/1.1", &snap, &tx);
        assert_eq!(st4, "200 OK");
        match rx.try_recv() {
            Ok(RemoteCommand::SetVolume(v)) => assert!((v - 0.65).abs() < 1e-4),
            other => panic!("unexpected cmd: {other:?}"),
        }

        let (st5, _, _) = dispatch_remote_request(
            "POST /api/cmd?action=output&val=lan%3A%2F%2Ftxlink%2F192.168.1.50%3A7880 HTTP/1.1",
            &snap,
            &tx,
        );
        assert_eq!(st5, "200 OK");
        match rx.try_recv() {
            Ok(RemoteCommand::SelectDevice(Some(id))) => {
                assert_eq!(id, "lan://txlink/192.168.1.50:7880");
            }
            other => panic!("unexpected cmd: {other:?}"),
        }

        let (st6, _, _) =
            dispatch_remote_request("POST /api/cmd?action=refresh_lan HTTP/1.1", &snap, &tx);
        assert_eq!(st6, "200 OK");
        assert!(matches!(rx.try_recv(), Ok(RemoteCommand::RefreshLanDevices)));
    }
}
