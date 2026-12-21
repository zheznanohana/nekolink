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
fn attributes(buf: &[u8], uid: &[u8], mode: u8) -> Option<[String; 3]> {
    if buf.get(..5)?[0] != 0 || &buf[1..5] != uid {
        return None;
    }
    let mut rest = &buf[5..];
    let mut result = Default::default();
    let out: &mut [String; 3] = &mut result;
    for (i, id) in [0, 1, 3].iter().enumerate().take(1 + mode as usize) {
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
    authorized: bool,
    status: &'static str,
    busy: bool,
    scan: Option<Instant>,
    devices: Vec<Value>,
    paired: Option<Value>,
    auto_address: bool,
    target: Option<Value>,
    conn: Option<i64>,
    handles: [i64; 3],
    pending: Option<(u64, &'static str, Instant)>,
    ready: bool,
    retry: Option<Instant>,
    attempt: usize,
    mode: u8,
    mute: bool,
    settings: bool,
    unmasked: bool,
    path: Option<PathBuf>,
    save_error: bool,
    feedback: &'static str,
    test_seq: Option<u64>,
    filter: String,
    draft: Option<String>,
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
    fn connect_error(&mut self, op: &str, error: &str) {
        // Retry only the same selected peripheral, using the platform's
        // address resolver. Never substitute a nearby phone or retry denial.
        if op == "connect"
            && !self.auto_address
            && !self.busy
            && self.authorized
            && self.target.is_some()
            && self.conn.is_none()
            && matches!(
                error,
                "the device was not found"
                    | "the device does not answer"
                    | "the device disconnected"
            )
        {
            self.auto_address = true;
            self.connect();
            return;
        }
        let message = match error {
            "permission denied: ancs" | "permission denied" => {
                "插件授权不足 · 请在商店确认本版本蓝牙和 ANCS 权限"
            }
            "Windows refused access" => "Windows 拒绝访问 · 请检查蓝牙设备访问权限",
            "GATT error 5" | "GATT error 8" | "GATT error 15" => {
                "通知访问被拒绝 · 检查配对与 iPhone 的共享系统通知"
            }
            "the device was not found"
            | "the device does not answer"
            | "the device disconnected" => "蓝牙未连通 · 请让 LightBlue 保持前台广播，重新扫描",
            "timed out" if op == "connect" => "蓝牙连接超时 · 尚未订阅通知，请检查广播后重试",
            _ if op == "data" => "无法订阅通知内容 · 检查 iPhone 的共享系统通知",
            _ if op == "source" => "无法订阅通知事件 · 检查 iPhone 的共享系统通知",
            _ => "ANCS 连接失败 · 请确认 iPhone 已在 Windows 蓝牙设置中配对",
        };
        if matches!(
            error,
            "permission denied: ancs"
                | "permission denied"
                | "Windows refused access"
                | "GATT error 5"
                | "GATT error 8"
                | "GATT error 15"
        ) {
            self.attempt = 0;
        }
        self.fail();
        if self.retry.is_none() {
            self.state(message);
        }
    }
    fn connect(&mut self) {
        if !self.authorized {
            return;
        }
        let Some(d) = self.target.clone() else { return };
        self.retry = None;
        let mut args = json!({"address":d["address"],"service":SERVICE});
        if !self.auto_address {
            args["addressType"] = d["addressType"].clone();
        }
        self.state(if self.auto_address {
            "正在通过 Windows 重新识别蓝牙地址…"
        } else {
            "正在连接蓝牙并查找 ANCS…"
        });
        self.request("connect", "gatt_connect", args);
    }
    fn reply(&mut self, m: &Value) {
        if self.test_seq.is_some() && m["seq"].as_u64() == self.test_seq {
            self.test_seq = None;
            self.feedback = if m["ok"] == true {
                "测试已发送。未看到？请检查 Windows 通知和勿扰模式。"
            } else {
                "发送失败，请检查通知权限或稍后重试。"
            };
            self.dirty = true;
            return;
        }
        if self.write_seq.is_some() && self.write_seq == m["seq"].as_u64() {
            self.write_seq = None;
            if m["ok"] != true && self.deadline.is_some() {
                self.finish();
                self.state("通知读取失败 · 请检查 iPhone 的共享系统通知权限");
            }
            return;
        }
        if self.pending.is_none_or(|(n, _, _)| m["seq"] != n) {
            // A cancelled or timed-out connect may still return a live handle.
            if let Some(conn) = m["conn"].as_i64() {
                if Some(conn) != self.conn && m["services"].is_array() {
                    self.rpc("gatt_close", json!({"conn":conn}));
                }
            }
            return;
        }
        let (_, op, _) = self.pending.unwrap();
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
            self.connect_error(op, m["error"].as_str().unwrap_or(""));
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
                    self.state(
                        "未发现完整 ANCS 服务 · 确认选择的是自己的 iPhone，并检查共享系统通知",
                    );
                    return;
                }
                self.handles = handles;
                self.state("蓝牙已连接 · 正在订阅通知内容…");
                self.request(
                    "data",
                    "gatt_subscribe",
                    json!({"conn":self.conn,"handle":handles[1]}),
                );
            }
            "data" => {
                self.state("正在订阅通知事件 · 如有系统提示，请允许共享通知");
                self.request(
                    "source",
                    "gatt_subscribe",
                    json!({"conn":self.conn,"handle":self.handles[0]}),
                );
            }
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
        if let Some(input) = m["values"]["filter"].as_str() {
            self.draft = Some(clean(input, 200));
        }
        self.dirty = true;
        match id {
            "stop" => {
                self.pending = None;
                self.target = None;
                self.disconnect();
                self.devices.clear();
                self.state("已停止")
            }
            "scan"
                if self.authorized
                    && !self.busy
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
            "inbox" => self.settings = false,
            "options" => self.settings = true,
            "test" if self.settings => {
                if self
                    .toast
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(3100))
                {
                    self.feedback = "请间隔 3 秒再测试。";
                } else {
                    let (t, b) = self.render(
                        "com.apple.MobileSMS",
                        "预览测试",
                        "会议改到下午三点，示例数字 123456",
                    );
                    self.test_seq =
                        Some(self.rpc("notify", json!({"title":format!("测试 · {t}"),"text":b})));
                    self.toast = Some(Instant::now());
                    self.feedback = "已请求测试弹窗。";
                }
            }
            "app" | "title" | "full" => {
                self.clear_data();
                self.mode = match id {
                    "title" => 1,
                    "full" => 2,
                    _ => 0,
                };
            }
            "mask" => {
                self.clear_data();
                self.unmasked = m["checked"] == false
            }
            "mute" => self.mute = m["checked"] == true,
            "save" => {
                self.filter = self.draft.take().unwrap_or_default();
                self.clear_data()
            }
            _ => {
                if self.authorized
                    && !self.busy
                    && self.target.is_none()
                    && self.pending.is_none()
                    && self.scan.is_none()
                {
                    let selected = if id == "paired" {
                        self.paired.clone()
                    } else {
                        id.strip_prefix("pick.")
                            .and_then(|s| s.parse::<usize>().ok())
                            .and_then(|i| self.devices.get(i).cloned())
                    };
                    if let Some(d) = selected {
                        self.target = Some(d);
                        self.auto_address = false;
                        self.attempt = 0;
                        self.connect()
                    }
                }
            }
        }
        if matches!(id, "app" | "title" | "full" | "mask" | "mute" | "save") {
            self.save_error = self.save().is_err();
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
                attributes(&self.rx, self.queue.front().unwrap(), self.mode)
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
            let (title, body) = self.render(&app, &title, &text);
            let hint = if self.mode == 2 {
                format!("{}  ·  {}", clean(&body, 165), app)
            } else {
                app
            };
            self.history
                .push_front((format!("{}    {}", local_time(), title), hint));

            self.history.truncate(20);
            self.dirty |= !self.settings;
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
            "config" => {
                let was_authorized = self.authorized;
                self.authorized = m["ancsGranted"] == true;
                if self.authorized {
                    if !was_authorized {
                        self.state("未连接")
                    }
                } else {
                    self.pending = None;
                    self.target = None;
                    self.disconnect();
                    self.devices.clear();
                    self.state("需要蓝牙和 iPhone 通知授权")
                }
            }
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
        if let Some((_, op, deadline)) = self.pending {
            if now >= deadline {
                self.connect_error(op, "timed out");
            }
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
                if self.mode >= 1 {
                    cmd.extend([1, 96, 0]);
                    if self.mode == 2 {
                        cmd.extend([3, 240, 0])
                    }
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
    let mut app = App {
        feedback: "无需连接 iPhone，使用示例消息预览。",
        ..Default::default()
    };
    if std::env::args().any(|a| a == "--preview") {
        app.status = "未连接";
        println!("{}", app.page());
        return;
    }
    if let Some(p) = std::env::args_os().skip_while(|s| s != "--data").nth(1) {
        app.load(p.into());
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

use std::{fs, path::PathBuf};

fn local_time() -> String {
    let mut t = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: GetLocalTime initializes the supplied writable SYSTEMTIME.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond)
}
fn display_name(id: &str) -> &str {
    match id.to_ascii_lowercase().as_str() {
        "com.tencent.xin" => "微信",
        "com.tencent.mqq" => "QQ",
        "com.apple.mobilesms" => "信息",
        "com.apple.mobilemail" => "邮件",
        "com.apple.mobilephone" => "电话",
        "com.apple.mobilecal" => "日历",
        "com.apple.reminders" => "提醒事项",
        "com.alipay.iphoneclient" => "支付宝",
        "com.tencent.wework" => "企业微信",
        "com.alibaba.dingtalk" => "钉钉",
        "com.google.gmail" => "Gmail",
        "net.whatsapp.whatsapp" => "WhatsApp",
        "ph.telegra.telegraph" => "Telegram",
        "com.microsoft.office.outlook" => "Outlook",
        "" => "iPhone",
        _ => id,
    }
}
// Mask runs of digits including spaced and hyphenated groups before rendering.
fn redact(s: &str) -> String {
    let mut out = String::new();
    let mut group = String::new();
    let flush = |g: &mut String, o: &mut String| {
        if g.chars().filter(|c| c.is_numeric()).count() >= 4 {
            o.extend(g.chars().map(|c| if c.is_numeric() { '•' } else { c }));
        } else {
            o.push_str(g)
        }
        g.clear()
    };
    for c in s.chars() {
        if c.is_numeric() || c.is_whitespace() || matches!(c, '-' | '–' | '‑' | '\u{200b}') {
            group.push(c)
        } else {
            flush(&mut group, &mut out);
            out.push(c)
        }
    }
    flush(&mut group, &mut out);
    out
}
impl App {
    fn load(&mut self, dir: PathBuf) {
        // Optional local hint from a user-selected Windows pairing. This is
        // never permission to connect; both the host grant and UI action apply.
        self.paired = fs::read_to_string(dir.join("paired-iphone.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|d| {
                let addr = d["address"].as_str()?;
                let ty = d["addressType"].as_str()?;
                if addr.len() != 12
                    || !addr.bytes().all(|v| v.is_ascii_hexdigit())
                    || addr == "000000000000"
                    || !matches!(ty, "public" | "random")
                {
                    return None;
                }
                Some(
                    json!({"address":addr,"addressType":ty,"name":"已配对的 iPhone","paired":true}),
                )
            });
        let path = dir.join("preferences.json");
        if let Ok(v) = fs::read(&path).and_then(|b| Ok(serde_json::from_slice::<Value>(&b)?)) {
            self.mode = v["mode"].as_u64().filter(|n| *n <= 2).unwrap_or(0) as u8;
            self.mute = v["mute"] == true;
            self.unmasked = v["mask"] == false;
            self.filter = clean(v["filter"].as_str().unwrap_or(""), 200);
        }
        self.path = Some(path);
    }
    fn save(&self) -> io::Result<()> {
        if let Some(p) = &self.path {
            fs::create_dir_all(p.parent().unwrap())?;
            let tmp = p.with_extension("tmp");
            fs::write(&tmp,json!({"mode":self.mode,"mute":self.mute,"mask":!self.unmasked,"filter":self.filter}).to_string())?;
            fs::rename(tmp, p)?;
        }
        Ok(())
    }
    fn render(&self, app: &str, title: &str, text: &str) -> (String, String) {
        let name = display_name(app);
        let t = if self.mode >= 1 && !title.is_empty() {
            format!("{name} · {title}")
        } else {
            name.to_string()
        };
        let b = if self.mode == 2 && !text.is_empty() {
            text
        } else {
            "收到一条新通知"
        };
        if self.unmasked {
            (clean(&t, 84), b.into())
        } else {
            (clean(&redact(&t), 84), redact(b))
        }
    }
    fn page(&self) -> Value {
        let mut sections = vec![json!({"rows":[{"kind":"tabs","buttons":[
 {"id":"inbox","label":format!("通知  {}",self.history.len()),"primary":!self.settings},
 {"id":"options","label":"设置","primary":self.settings}]}]})];
        let mut doc = json!({"schema":"nekopage/1","icon":"phone","route":"home"});
        if self.settings {
            sections.push(json!({"title":"通知预览","rows":[
 {"kind":"tabs","buttons":[{"id":"app","label":"仅应用","primary":self.mode==0},{"id":"title","label":"含标题","primary":self.mode==1},{"id":"full","label":"含正文","primary":self.mode==2}]},
 {"kind":"switch","id":"mask","title":"遮挡疑似验证码","hint":"在弹窗和侧栏中隐藏连续 4 位及以上数字。无法识别所有格式。","checked":!self.unmasked},
 {"kind":"switch","id":"mute","title":"仅在侧栏显示","hint":"关闭新消息弹窗，不影响手动测试。","checked":self.mute},
 {"title":"Windows 通知","hint":self.feedback,"buttons":[{"id":"test","label":"测试弹窗","primary":true}]}]}));
            sections.push(json!({"title":"应用过滤","rows":[
 {"kind":"input","id":"filter","title":"屏蔽应用 ID","hint":"多个 ID 用逗号分隔","value":self.filter},
 {"title":"例如 com.apple.MobileSMS","hint":"应用 ID 可在通知下方查看。","buttons":[{"id":"save","label":"应用过滤"}]}]}));
            doc["message"] = json!(if self.save_error {
                "偏好保存失败，当前设置仅本次生效。"
            } else {
                "切换预览、遮挡或应用过滤会清空侧栏记录，不会清除 Windows 通知历史。"
            });
        } else {
            let busy = self.scan.is_some() || self.target.is_some() || self.pending.is_some();
            let button = if busy {
                json!({"id":"stop","label":if self.ready{"断开"}else{"停止"}})
            } else {
                json!({"id":"scan","label":"扫描 8 秒","primary":true,"disabled":self.busy || !self.authorized})
            };
            let hint = if !self.authorized {
                "在 NekoDrop 3.5.9+ 的商店中找到已安装的 NekoLink，开启蓝牙和「读取 iPhone 通知（ANCS）」并确认。".to_owned()
            } else if self.busy {
                "AirDrop 优先，已暂停新请求。".to_owned()
            } else if self.target.as_ref().is_some_and(|d| d["paired"] == true) {
                "已配对的 iPhone · 不必等待再次配对".to_owned()
            } else if let Some(d) = &self.target {
                format!(
                    "{}  ·  {}",
                    d["name"].as_str().unwrap_or("iPhone"),
                    d["address"].as_str().unwrap_or("")
                )
            } else {
                "在 LightBlue 开启 Heart Rate 广播，配对后允许共享系统通知。".into()
            };
            let mut rows = vec![json!({"title":self.status,"hint":hint,"buttons":[button]})];
            if !busy && self.authorized {
                if self.paired.is_some() {
                    rows.push(json!({"title":"已配对的 iPhone","hint":"使用这台电脑保存的蓝牙地址，不重新配对。",
                        "buttons":[{"id":"paired","label":"直接连接","disabled":self.busy}]}));
                }
                for (i, d) in self.devices.iter().enumerate() {
                    rows.push(json!({"title":d["name"],"hint":format!("{}  ·  {} dBm",d["address"].as_str().unwrap_or(""),d["rssi"]),
 "buttons":[{"id":format!("pick.{i}"),"label":"连接","disabled":self.busy}]}))
                }
            }
            sections.push(json!({"title":"iPhone 连接","rows":rows}));
            let mut recent: Vec<_> = self
                .history
                .iter()
                .map(|(t, b)| json!({"title":t,"hint":b}))
                .collect();
            if recent.is_empty() {
                recent.push(json!({"title":if self.ready{"等待新通知"}else{"暂无通知"},"hint":if self.ready{"只显示连接后收到的消息。"}else{"连接 iPhone 后，新消息会显示在这里。"}}));
            } else {
                doc["footer"] = json!({"id":"clear","label":"清空记录"});
            }
            sections.push(json!({"title":format!("最近通知  ·  {}",["仅应用","含标题","含正文"][self.mode as usize]),"rows":recent}));
        }
        doc["sections"] = json!(sections);
        doc
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn linked() -> App {
        App {
            authorized: true,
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
    fn no_ble_before_consent() {
        let mut a = App::default();
        let scan = json!({"do":"ui_action","source":"page","route":"home","id":"scan"});
        a.event(&json!({"do":"config"}));
        a.event(&scan);
        assert!(a.scan.is_none() && a.pending.is_none());
        a.event(&json!({"do":"config","ancsGranted":true}));
        a.event(&scan);
        assert!(a.scan.is_some());
        a.event(&json!({"do":"config","ancsGranted":false}));
        assert!(a.scan.is_none() && a.conn.is_none() && a.target.is_none());
    }
    #[test]
    fn private_by_default() {
        let mut a = linked();
        value(&mut a, 1, "0000010101020304");
        value(&mut a, 2, "0001020304000300616263010300616263030300616263");
        assert_eq!(a.history[0].1, "abc");
        assert!(a.history[0].0.ends_with("abc"));
    }
    #[test]
    fn fragments() {
        let mut a = linked();
        a.mode = 2;
        value(&mut a, 1, "0000010101020304");
        value(&mut a, 2, "0001020304000300616263010300e4");
        assert!(a.history.is_empty());
        value(&mut a, 2, "b8ad030300616263");
        assert!(a.history[0].0.ends_with("中"));
        a.action(&json!({"source":"page","route":"home","id":"app","checked":false}));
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
        let seq = a.pending.unwrap().0;
        a.action(&json!({"source":"page","route":"home","id":"stop"}));
        assert!(a.pending.is_none());
        a.reply(&json!({"seq":seq,"ok":true,"conn":4,"services":[]}));
        assert!(a.conn.is_none() && a.target.is_none());
    }
    #[test]
    fn paired_retries_same_device_once_but_never_denial() {
        let mut a = App {
            paired: Some(json!({"address":"001122334455","addressType":"random"})),
            ..Default::default()
        };
        let pick = json!({"source":"page","route":"home","id":"paired"});
        a.action(&pick);
        assert!(a.pending.is_none());
        a.event(&json!({"do":"config","ancsGranted":true}));
        a.action(&pick);
        let seq = a.pending.unwrap().0;
        a.reply(&json!({"seq":seq,"ok":false,"error":"the device does not answer"}));
        assert!(a.auto_address);
        assert_eq!(a.target.as_ref().unwrap()["address"], "001122334455");
        a.reply(
            &json!({"seq":a.pending.unwrap().0,"ok":false,"error":"the device does not answer"}),
        );
        assert!(a.target.is_none() && a.pending.is_none() && a.status.contains("未连通"));
        a.action(&pick);
        a.reply(&json!({"seq":a.pending.unwrap().0,"ok":false,"error":"Windows refused access"}));
        assert!(a.pending.is_none() && a.status.contains("拒绝"));
    }
    #[test]
    fn failed_write_unblocks_queue() {
        let mut a = linked();
        value(&mut a, 1, "0000010101020304");
        a.reply(&json!({"seq":a.write_seq.unwrap(),"ok":false}));
        assert!(a.queue.is_empty() && a.deadline.is_none())
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    #[test]
    fn three_levels() {
        let mut a = App::default();
        let render = |a: &App| a.render("com.tencent.xin", "Alice", "meeting");
        assert_eq!(render(&a), ("微信".into(), "收到一条新通知".into()));
        a.mode = 1;
        assert_eq!(render(&a), ("微信 · Alice".into(), "收到一条新通知".into()));
        a.mode = 2;
        assert_eq!(render(&a).1, "meeting");
        assert_eq!(display_name("org.test.unknown"), "org.test.unknown");
    }
    #[test]
    fn mask_both_fields() {
        let mut a = App {
            mode: 2,
            ..Default::default()
        };
        let (t, b) = a.render(
            "com.apple.MobileSMS",
            "验证码 123456",
            "示例 12-34 56，３４５６",
        );
        assert_eq!(t, "信息 · 验证码 ••••••");
        assert_eq!(b, "示例 ••-•• ••，••••");
        assert_eq!(redact("约 3 点见"), "约 3 点见");
        a.unmasked = true;
        assert_eq!(a.render("", "code", "123456").1, "123456");
    }
    #[test]
    fn title_does_not_require_message() {
        let mut data = hex::decode("0001020304000300616263010300646566").unwrap();
        assert_eq!(
            attributes(&data, &[1, 2, 3, 4], 1).unwrap(),
            ["abc", "def", ""]
        );
        assert!(attributes(&data, &[1, 2, 3, 4], 2).is_none());
        data.extend([3, 0, 0]);
        assert!(attributes(&data, &[1, 2, 3, 4], 2).is_some());
    }
    #[test]
    fn persist_preferences_only() {
        let dir = std::env::temp_dir().join(format!("nekolink-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut a = App::default();
        a.load(dir.clone());
        a.mode = 1;
        a.mute = true;
        a.filter = "test.app".into();
        a.history.push_back(("secret".into(), "private".into()));
        a.save().unwrap();
        a.save().unwrap();
        let mut b = App::default();
        b.load(dir.clone());
        assert_eq!((b.mode, b.mute, b.filter.as_str()), (1, true, "test.app"));
        let path = dir.join("preferences.json");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({"mode":1,"mute":true,"filter":"test.app","mask":true})
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn sidebar_contract() {
        let mut a = App::default();
        for settings in [true, false] {
            a.settings = settings;
            let page = a.page();
            let mut ids = std::collections::HashSet::new();
            for section in page["sections"].as_array().unwrap() {
                for row in section["rows"].as_array().unwrap() {
                    if let Some(id) = row["id"].as_str() {
                        assert!(ids.insert(id));
                    }
                    for b in row["buttons"].as_array().into_iter().flatten() {
                        assert!(ids.insert(b["id"].as_str().unwrap()));
                    }
                }
            }
            for id in ["inbox", "options"] {
                assert!(ids.contains(id))
            }
            assert_eq!(ids.contains("test"), settings);
            assert_eq!(ids.contains("mask"), settings);
            assert_eq!(ids.contains("scan"), !settings);
        }
        assert_eq!(local_time().len(), 8)
    }
}
