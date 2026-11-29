"""Line-oriented ebusd peer. Unknown commands never get a successful reply."""
import json
import socketserver
import time
from pathlib import Path

ZONE = "Z1OpMode"
WRITABLE = {ZONE, "Hc1HeatCurve", "Hc1MinFlowTempDesired"}
registers = {
    ZONE: "auto", "Hc1HeatCurve": "0.55", "Hc1MinFlowTempDesired": "20",
    "Hc1MaxFlowTempDesired": "45", "Z1DayTemp": "21", "Z1NightTemp": "19",
    "DisplayedOutsideTemp": "6", "HwcStorageTemp": "44", "HwcOpMode": "auto",
    "HwcSFMode": "auto", "HwcTempDesired": "45", "Hc1ActualFlowTempDesired": "32",
}
for day in "Monday Tuesday Wednesday Thursday Friday Saturday Sunday".split():
    registers["HwcTimer_" + day] = "04:00;07:00;13:00;16:00;22:00;-:-"
hmu = {"RunDataStatuscode": "Heating_Compressor_active", "Status01": "32;30;6;-;-;on",
       "RunDataFlowTemp": "32", "RunDataReturnTemp": "29", "HwcMode": "off"}


class Peer(socketserver.StreamRequestHandler):
    def handle(self):
        command = self.rfile.readline(4096).decode().strip()
        reply = "ERR: unknown command"
        match command.split():
            case ["read", "-f", "-c", circuit, reg]:
                source = {"700": registers, "hmu": hmu}.get(circuit, {})
                reply = source.get(reg, "ERR: not found")
                if reg == "Z1NightTemp" and Path("/tmp/invalid").exists():
                    reply = "30"
            case ["write", "-c", "700", reg, value] if reg in WRITABLE:
                # Acknowledge but do not apply: only a fresh read detects this fault.
                if not (reg == ZONE and value == "night" and Path("/tmp/partial").exists()):
                    registers[reg] = value
                reply = "done"
        with open("/tmp/bus.jsonl", "a") as log:
            print(json.dumps([time.time_ns(), command, reply]), file=log)
        self.wfile.write((reply + "\n\n").encode())


with socketserver.TCPServer(("127.0.0.1", 8888), Peer) as server:
    server.serve_forever()
