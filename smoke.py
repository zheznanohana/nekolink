"""Offline NPP v3 smoke test against the release binary. No Bluetooth required."""
import json
import subprocess
import sys

p = subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                     encoding="utf-8")
def send(cmd, **kw):
    print(json.dumps({"do": cmd, **kw}), file=p.stdin, flush=True)
def read(call):
    msg = json.loads(p.stdout.readline())
    assert msg["call"] == call, msg
    print(msg["seq"], call)
    return msg
def ok(req, **kw):
    send("reply", seq=req["seq"], ok=True, **kw)
def action(key):
    send("ui_action", source="page", route="home", id=key)
try:
    send("config", ancsGranted=True)
    assert read("set_page")["page"]["icon"] == "phone"
    action("options")
    assert read("set_page")["page"]["sections"][1]["rows"][1]["checked"]
    action("full")
    read("set_page")
    action("test")
    toast = read("notify")
    assert "123456" not in toast["text"] and "••••••" in toast["text"]
    read("set_page")
    ok(toast)
    read("set_page")
    action("app")
    read("set_page")
    action("inbox")
    read("set_page")
    action("scan")
    req = read("ble_scan")
    assert req["on"] and not req["active"]
    ok(req)
    read("set_page")
    send("ble", address="01:02:03:04:05:06", addressType="random", rssi=-51,
         services=["0000180d-0000-1000-8000-00805f9b34fb"])
    assert not read("ble_scan")["on"]
    assert len(read("set_page")["page"]["sections"][1]["rows"]) == 2
    action("pick.0")
    req = read("gatt_connect")
    read("set_page")
    chars = ["9fbf120d-6301-42d9-8c58-25e699a21dbd",
             "22eac6e9-24d6-4bb5-be44-b36ace7c7bfb",
             "69d1d8f3-45e1-49a8-9821-9bbdfdaad9d9"]
    ok(req, conn=9, services=[dict(uuid=req["service"], characteristics=[
        dict(uuid=u, handle=i+1) for i, u in enumerate(chars)])])
    for h in [2, 1]:
        req = read("gatt_subscribe")
        assert req["handle"] == h
        assert "订阅" in read("set_page")["page"]["sections"][1]["rows"][0]["title"]
        ok(req)
    read("set_page")
    send("gatt_value", conn=9, handle=1, data="0000010101020304")
    req = read("gatt_write")
    assert req["data"] == "000102030400"
    ok(req)
    send("gatt_value", conn=9, handle=2, data="0001020304000300616263")
    assert read("notify")["title"] == "abc"
    read("set_page")
    send("radio_yield", on=True)
    read("set_page")
    send("gatt_value", conn=9, handle=1, data="0000010102020304")
    action("stop")
    read("gatt_close")
    read("set_page")
    send("quit")
    assert p.wait(timeout=3) == 0
    print("PASS")
finally:
    if p.poll() is None:
        p.kill()
