# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""A loopback-only page for checking native Wayland Firefox touch handling."""
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qs, urlsplit

PAGE = b"""<!doctype html>
<meta charset="utf-8">
<title>BuntOS Firefox touch probe</title>
<style>
body { margin: 0; font: 20px sans-serif; overflow: hidden; }
label { position: absolute; left: 80px; top: 200px; }
#slider { position: absolute; left: 80px; top: 300px; width: 600px;
  height: 90px; overflow-x: scroll; background: #dbefe6; }
#track { width: 1800px; height: 72px; display: flex; justify-content: space-around; }
input { width: 28px; height: 28px; }
</style>
<label><input id="check" type="checkbox">Touch check</label>
<div id="slider"><div id="track"><span>One</span><span>Two</span><span>Three</span>
<span>Four</span><span>Five</span><span>Six</span></div></div>
<script>
const check = document.querySelector("#check");
const slider = document.querySelector("#slider");
let touches = 0;
function report() {
  fetch("/state?" + new URLSearchParams({
    touch: touches, checked: Number(check.checked), x: slider.scrollLeft,
    width: innerWidth, height: innerHeight
  }));
}
addEventListener("touchstart", () => { touches += 1; report(); }, {passive:true});
check.addEventListener("change", report);
slider.addEventListener("scroll", report, {passive:true});
report();
</script>
"""


class Probe(BaseHTTPRequestHandler):
    def do_GET(self):
        path = urlsplit(self.path)
        if path.path == "/state":
            values = parse_qs(path.query)
            state = " ".join(f"{key}={int(values[key][0])}" for key in ("touch", "checked", "x", "width", "height"))
            print(state, flush=True)
            self.send_response(204)
            self.end_headers()
            return
        if path.path != "/":
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(PAGE)


server = HTTPServer(("127.0.0.1", 18765), Probe)
print("LISTENING", flush=True)
server.serve_forever()
