use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::{self, BufRead, Write},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
const SERVICE: &str = "7905f431-b5ce-4e99-a40f-4b1e122d00d0";
const NS: &str = "9fbf120d-6301-42d9-8c58-25e699a21dbd";
const DS: &str = "22eac6e9-24d6-4bb5-be44-b36ace7c7bfb";
const CP: &str = "69d1d8f3-45e1-49a8-9821-9bbdfdaad9d9";
fn clean(s: &str, n: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(n).collect()
}
fn attributes(buf: &[u8], uid: &[u8], preview: bool) -> Option<[String; 3]> {
    if buf.get(..5)?[0] != 0 || &buf[1..5] != uid {
        return None;
    }
    let mut rest = &buf[5..];
    let mut result = Default::default();
    let out: &mut [String; 3] = &mut result;
    for (i, id) in [0, 1, 3]
        .iter()
        .enumerate()
        .take(if preview { 3 } else { 1 })
    {
        let header = rest.get(..3)?;
        if header[0] != *id {
            return None;
        }
        let len = u16::from_le_bytes([header[1], header[2]]) as usize;
        out[i] = clean(
            &String::from_utf8_lossy(rest.get(3..3 + len)?),
            if i == 2 { 180 } else { 80 },
        );
        rest = &rest[3 + len..];
    }
    Some(result)
}
#[derive(Default)]
struct App {
    seq: u64,
    status: &'static str,
    busy: bool,
    scan: Option<Instant>,
    devices: Vec<Value>,
    target: Option<Value>,
    conn: Option<i64>,
    handles: [i64; 3],
    pending: Option<(u64, &'static str, Instant)>,
    ready: bool,
    retry: Option<Instant>,
    attempt: usize,
    preview: bool,
    mute: bool,
    filter: String,
    history: VecDeque<(String, String)>,
    queue: VecDeque<Vec<u8>>,
    rx: Vec<u8>,
    deadline: Option<Instant>,
    write_seq: Option<u64>,
    toast: Option<Instant>,
    dirty: bool,
}
impl App {
    fn rpc(&mut self, name: &str, mut args: Value) -> u64 {
        self.seq += 1;
        args["call"] = json!(name);
        args["seq"] = json!(self.seq);
        println!("{}", args);
        self.seq
    }
    fn request(&mut self, op: &'static str, cmd: &str, args: Value) {
        let seq = self.rpc(cmd, args);
        self.pending = Some((seq, op, Instant::now() + Duration::from_secs(36)));
    }
    fn state(&mut self, s: &'static str) {
        self.status = s;
        self.dirty = true
    }
    fn page(&self) -> Value {
        let mut rows = vec![
            json!({"title":self.status,"hint":if self.busy{"AirDrop 优先 · 已暂停扫描和新请求"}else{"在 iPhone 的 LightBlue 中开启 Heart Rate 虚拟外设广播。配对后允许共享系统通知。"},
 "buttons":[{"id":"scan","label":"扫描 8 秒","primary":true,"disabled":self.busy||self.scan.is_some()||self.target.is_some()||self.pending.is_some()},
 {"id":"stop","label":"断开 / 停止"}]}),
        ];
        if let Some(d) = &self.target {
            rows.push(json!({"title":d["name"],"hint":d["address"]}))
        } else if self.scan.is_none() {
            for (i, d) in self.devices.iter().enumerate() {
                rows.push(json!({"title":d["name"],"hint":format!("{}  ·  {} dBm",d["address"].as_str().unwrap_or(""),d["rssi"]),
 "buttons":[{"id":format!("pick.{i}"),"label":"连接","disabled":self.busy||self.pending.is_some()}]}))
            }
        }
        let mut recent: Vec<_> = self
            .history
            .iter()
            .map(|(t, b)| json!({"title":t,"hint":b}))
            .collect();
        if recent.is_empty() {
            recent.push(
                json!({"title":"暂无新通知","hint":"仅保留本次连接的最近 20 条，不写入文件。"}),
            )
        }
        json!({"schema":"nekopage/1","icon":"phone","route":"home","sections":[
 {"title":"iPhone 连接 · 实验版","rows":rows},
 {"title":"通知设置","rows":[
 {"kind":"checkbox","id":"preview","title":"显示新通知的标题和正文（可能包含验证码）","checked":self.preview},
 {"kind":"checkbox","id":"mute","title":"仅在此页显示，不弹出系统通知","checked":self.mute},
 {"kind":"input","title":"屏蔽应用 ID（逗号分隔）","id":"filter","value":self.filter,"hint":"例如 com.apple.MobileSMS"},
 {"title":"应用 ID 显示在通知下方","buttons":[{"id":"save","label":"应用过滤"}]}]},
 {"title":"最近通知","rows":recent}],"footer":{"id":"clear","label":"清空记录"}})
    }
    fn stop_scan(&mut self) {
        if self.scan.take().is_some() {
            self.rpc("ble_scan", json!({"on":false}));
        }
    }
    fn clear_data(&mut self) {
        self.queue.clear();
        self.rx.clear();
        self.write_seq = None;
        self.deadline = None;
        self.history.clear();
        self.dirty = true;
    }
    fn disconnect(&mut self) {
        self.stop_scan();
        self.clear_data();
        self.ready = false;
        if let Some(c) = self.conn.take() {
            self.rpc("gatt_close", json!({"conn":c}));
        }
        self.retry = None;
    }
    fn fail(&mut self) {
        self.disconnect();
        self.pending = None;
        if self.target.is_some() && (1..3).contains(&self.attempt) {
            self.retry = Some(Instant::now() + Duration::from_secs([10, 30, 90][self.attempt]));
            self.attempt += 1;
            self.state("连接中断 · 等待重连");
            return;
        }
        self.target = None;
        self.state("连接失败 · 请检查配对与共享系统通知权限后重试")
    }
    fn connect(&mut self) {
        let Some(d) = self.target.clone() else { return };
        self.retry = None;
        self.state("正在连接 · 请确认 iPhone 配对提示");
        self.request(
            "connect",
            "gatt_connect",
            json!({"address":d["address"],"addressType":d["addressType"],"service":SERVICE}),
        );
    }
    fn reply(&mut self, m: &Value) {
        if self.write_seq.is_some() && self.write_seq == m["seq"].as_u64() {
            self.write_seq = None;
            if m["ok"] != true && self.deadline.is_some() {
                self.finish();
                self.state("通知读取失败 · 请检查 iPhone 的共享系统通知权限");
            }
            return;
        }
        let Some((n, op, _)) = self.pending else {
            return;
        };
        if m["seq"] != n {
            return;
        }
        self.pending = None;
        if op == "scan" {
            if m["ok"] != true {
                self.stop_scan();
                self.state("扫描失败 · 请检查蓝牙和插件权限")
            } else if self.scan.is_none() {
                self.rpc("ble_scan", json!({"on":false}));
                self.dirty = true
            }
            return;
        }
        if op == "connect" {
            self.conn = m["conn"].as_i64()
        }
        if self.target.is_none() || self.busy {
            self.disconnect();
            self.target = None;
            self.state("连接已取消");
            return;
        }
        if m["ok"] != true || self.conn.is_none() {
            self.fail();
            return;
        }
        match op {
            "connect" => {
                let mut handles = [0; 3];
                for s in m["services"].as_array().into_iter().flatten() {
                    if s["uuid"] != SERVICE {
                        continue;
                    }
                    for c in s["characteristics"].as_array().into_iter().flatten() {
                        for (i, id) in [NS, DS, CP].iter().enumerate() {
                            if c["uuid"] == *id {
                                handles[i] = c["handle"].as_i64().unwrap_or(0)
                            }
                        }
                    }
                }
                if handles.contains(&0) {
                    self.fail();
                    return;
                }
                self.handles = handles;
                self.request(
                    "data",
                    "gatt_subscribe",
                    json!({"conn":self.conn,"handle":handles[1]}),
                );
            }
            "data" => self.request(
                "source",
                "gatt_subscribe",
                json!({"conn":self.conn,"handle":self.handles[0]}),
            ),
            "source" => {
                self.ready = true;
                self.state("已连接 · 正在接收新通知")
            }
            _ => {}
        }
    }
    fn action(&mut self, m: &Value) {
        if m["source"] != "page" || m["route"] != "home" {
            return;
        }
        let id = m["id"].as_str().unwrap_or("");
        self.dirty = true;
        match id {
            "stop" => {
                self.target = None;
                self.disconnect();
                self.devices.clear();
                self.state("已停止")
            }
            "scan"
                if !self.busy
                    && self.target.is_none()
                    && self.pending.is_none()
                    && self.scan.is_none() =>
            {
                self.devices.clear();
                self.state("正在查找 Heart Rate…");
                self.scan = Some(Instant::now() + Duration::from_secs(8));
                self.request("scan", "ble_scan", json!({"on":true,"active":false}));
            }
            "clear" => self.clear_data(),
            "preview" => {
                self.clear_data();
                self.preview = m["checked"] == true
            }
            "mute" => self.mute = m["checked"] == true,
            "save" => {
                self.filter = clean(m["values"]["filter"].as_str().unwrap_or(""), 200);
                self.clear_data()
            }
            _ => {
                if !self.busy
                    && self.target.is_none()
                    && self.pending.is_none()
                    && self.scan.is_none()
                {
                    if let Some(i) = id
                        .strip_prefix("pick.")
                        .and_then(|s| s.parse::<usize>().ok())
                    {
                        if let Some(d) = self.devices.get(i) {
                            self.target = Some(d.clone());
                            self.attempt = 0;
                            self.connect()
                        }
                    }
                }
            }
        }
    }
    fn receive(&mut self, m: &Value) {
        let Some(data) = m["data"].as_str().and_then(|s| hex::decode(s).ok()) else {
            return;
        };
        if m["handle"] == self.handles[0] {
            // Only new, non-silent events, never the pre-existing lock screen backlog.
            if data.len() == 8
                && data[0] == 0
                && data[1] & 5 == 0
                && self.queue.len() < 32
                && !self.queue.iter().any(|x| x == &data[4..])
            {
                self.queue.push_back(data[4..].to_vec())
            }
        } else if m["handle"] == self.handles[1] && self.deadline.is_some() {
            if self.rx.len() + data.len() > 2048 {
                return;
            }
            self.rx.extend(data);
            let Some([app, title, text]) =
                attributes(&self.rx, self.queue.front().unwrap(), self.preview)
            else {
                return;
            };
            self.finish();
            if self
                .filter
                .split([',', '，'])
                .any(|v| !v.trim().is_empty() && v.trim().eq_ignore_ascii_case(&app))
            {
                return;
            }
            let title = if title.is_empty() {
                "iPhone 新通知".into()
            } else {
                title
            };
            let body = if text.is_empty() {
                app
            } else {
                format!("{app} · {text}")
            };
            self.history.push_front((title.clone(), body.clone()));
            self.history.truncate(20);
            self.dirty = true;
            if !self.mute
                && self
                    .toast
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(3100))
            {
                self.rpc("notify", json!({"title":title,"text":body}));
                self.toast = Some(Instant::now());
            }
        }
    }
    fn finish(&mut self) {
        self.queue.pop_front();
        self.write_seq = None;
        self.deadline = None;
        self.rx.clear()
    }
    fn event(&mut self, m: &Value) {
        match m["do"].as_str().unwrap_or("") {
            "config" => self.state("未连接 · 请先开启 LightBlue"),
            "ui_action" => self.action(m),
            "reply" => self.reply(m),
            "radio_yield" => {
                self.busy = m["on"] == true;
                self.dirty = true;
                if self.busy {
                    if self.scan.is_some() {
                        self.stop_scan();
                        self.devices.clear();
                        self.state("扫描已取消 · 传输结束后可重新扫描")
                    }
                    self.queue.clear();
                    self.rx.clear();
                    self.write_seq = None;
                    self.deadline = None;
                }
            }
            "ble_stopped" if self.scan.is_some() => {
                self.stop_scan();
                self.state("扫描中断，请重试")
            }
            "ble" if self.scan.is_some() && !self.busy && self.devices.len() < 12 => {
                let name = clean(m["name"].as_str().unwrap_or(""), 48);
                if (m["services"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|s| s == "0000180d-0000-1000-8000-00805f9b34fb" || s == "180d")
                    || name.to_lowercase().contains("heart rate"))
                    && m["address"].is_string()
                    && !self.devices.iter().any(|d| d["address"] == m["address"])
                {
                    self.devices.push(json!({"address":m["address"],"addressType":m["addressType"],"name":if name.is_empty(){"Heart Rate"}else{&name},"rssi":m["rssi"]}));
                }
            }
            "gatt_closed" if self.conn.is_some() && m["conn"] == self.conn.unwrap() => {
                self.conn = None;
                self.disconnect();
                self.pending = None;
                if self.attempt < 3 {
                    self.retry =
                        Some(Instant::now() + Duration::from_secs([10, 30, 90][self.attempt]));
                    self.attempt += 1;
                    self.state("连接中断 · 等待重连")
                } else {
                    self.fail()
                }
            }
            "gatt_value" if self.ready && !self.busy && m["conn"] == self.conn.unwrap() => {
                self.receive(m)
            }
            _ => {}
        }
    }
    fn tick(&mut self) {
        let now = Instant::now();
        if self.scan.is_some_and(|t| now >= t) {
            self.stop_scan();
            self.state(if self.devices.is_empty() {
                "未找到设备 · 请保持 LightBlue 在前台"
            } else {
                "仅连接你自己的 iPhone"
            })
        }
        if self.pending.is_some_and(|p| now >= p.2) {
            self.fail()
        }
        if !self.busy && self.retry.is_some_and(|t| now >= t) {
            self.connect()
        }
        if self.deadline.is_some_and(|t| now >= t) {
            self.finish()
        }
        if self.ready && !self.busy && self.deadline.is_none() {
            if let Some(uid) = self.queue.front() {
                let mut cmd = vec![0];
                cmd.extend(uid);
                cmd.push(0);
                if self.preview {
                    cmd.extend([1, 96, 0, 3, 240, 0])
                }
                self.write_seq=Some(self.rpc("gatt_write",json!({"conn":self.conn,"handle":self.handles[2],"response":true,"data":hex::encode(cmd)})));
                self.deadline = Some(now + Duration::from_secs(5));
            }
        }
        if self.dirty {
            self.dirty = false;
            self.rpc("set_page", json!({"page":self.page()}));
        }
    }
}
fn main() {
    let mut app = App::default();
    if std::env::args().any(|a| a == "--preview") {
        app.status = "未连接";
        println!("{}", app.page());
        return;
    }
    let (tx, rx) = mpsc::sync_channel(128);
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(m) = serde_json::from_str::<Value>(&line) {
                if tx.send(m).is_err() {
                    break;
                }
            }
        }
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(m) if m["do"] == "quit" => break,
            Ok(m) => app.event(&m),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            _ => {}
        }
        app.tick();
        if io::stdout().flush().is_err() {
            break;
        }
    }
    app.disconnect();
}

#[cfg(test)]
mod tests {
    use super::*;
    fn linked() -> App {
        App {
            ready: true,
            conn: Some(3),
            target: Some(json!({"address":"test"})),
            handles: [1, 2, 3],
            ..Default::default()
        }
    }
    fn value(app: &mut App, h: i64, data: &str) {
        app.event(&json!({"do":"gatt_value","conn":3,"handle":h,"data":data}));
        app.tick()
    }
    #[test]
    fn private_by_default() {
        let mut a = linked();
        value(&mut a, 1, "0000010101020304");
        value(&mut a, 2, "0001020304000300616263010300616263030300616263");
        assert_eq!(a.history[0].1, "abc");
        assert_eq!(a.history[0].0, "iPhone 新通知");
    }
    #[test]
    fn fragments() {
        let mut a = linked();
        a.preview = true;
        value(&mut a, 1, "0000010101020304");
        value(&mut a, 2, "0001020304000300616263010300e4");
        assert!(a.history.is_empty());
        value(&mut a, 2, "b8ad030300616263");
        assert_eq!(a.history[0].0, "中");
        a.action(&json!({"source":"page","route":"home","id":"preview","checked":false}));
        assert!(a.history.is_empty());
    }
    #[test]
    fn filtered() {
        let mut a = linked();
        a.filter = "x, ABC".into();
        value(&mut a, 1, "0000010101020304");
        value(&mut a, 2, "0001020304000300616263");
        assert!(a.history.is_empty() && a.toast.is_none() && a.deadline.is_none());
    }
    #[test]
    fn ignore_old_or_silent() {
        let mut a = linked();
        for data in [
            "0004010101020304",
            "0001010101020304",
            "0200010101020304",
            "00",
        ] {
            value(&mut a, 1, data)
        }
        assert!(a.deadline.is_none());
    }
    #[test]
    fn yield_stops_scan_and_defers_reconnect() {
        let mut a = App {
            scan: Some(Instant::now()),
            ..Default::default()
        };
        a.event(&json!({"do":"radio_yield","on":true}));
        assert!(a.scan.is_none());
        let mut a = linked();
        a.event(&json!({"do":"radio_yield","on":true}));
        value(&mut a, 1, "0000010101020304");
        assert!(a.deadline.is_none());
        a.event(&json!({"do":"gatt_closed","conn":3}));
        assert!(a.retry.is_some());
        a.retry = Some(Instant::now());
        a.tick();
        assert!(a.pending.is_none());
        a.event(&json!({"do":"radio_yield","on":false}));
        a.tick();
        assert_eq!(a.pending.unwrap().1, "connect");
        a.action(&json!({"source":"page","route":"home","id":"stop"}));
        a.reply(&json!({"seq":a.pending.unwrap().0,"ok":true,"conn":4}));
        assert!(a.conn.is_none() && a.target.is_none());
    }
    #[test]
    fn failed_write_unblocks_queue() {
        let mut a = linked();
        value(&mut a, 1, "0000010101020304");
        a.reply(&json!({"seq":a.write_seq.unwrap(),"ok":false}));
        assert!(a.queue.is_empty() && a.deadline.is_none())
    }
}
