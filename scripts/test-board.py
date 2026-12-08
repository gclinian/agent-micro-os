#!/usr/bin/env python3
"""Boot the shipping ELF and exercise the nRF51 peripherals with QEMU."""
import argparse
import json
import os
import socket
import subprocess
import tempfile
from contextlib import ExitStack
from pathlib import Path
from time import monotonic


def expect(stream, line, trace):
    deadline = monotonic() + 5
    seen = []
    while monotonic() < deadline:
        value = stream.readline().decode().strip()
        seen.append(value)
        trace.append(value)
        if value == line:
            return
        if not value or "fault=" in value:
            break
    raise RuntimeError(f"expected {line!r}, received {seen}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("elf", nargs="?", default="target/thumbv6m-none-eabi/release/wakeframe-microbit")
    parser.add_argument("--trace", type=Path, help="save the UART capture for desktop replay")
    args = parser.parse_args()
    trace = []
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        paths = {}
        listeners = {}
        for name in ("uart", "qtest", "qmp"):
            path = Path(directory, name)
            sock = stack.enter_context(socket.socket(socket.AF_UNIX))
            sock.settimeout(5)
            sock.bind(str(path))
            sock.listen()
            paths[name] = f"unix:{path}"
            listeners[name] = sock
        vm = subprocess.Popen([
            os.environ.get("QEMU", "qemu-system-arm"), "-M", "microbit",
            "-display", "none", "-monitor", "none", "-serial", paths["uart"],
            "-qtest", paths["qtest"], "-qtest-log", "/dev/null", "-qmp", paths["qmp"],
            "-kernel", args.elf,
        ])
        stack.callback(vm.wait)
        stack.callback(vm.terminate)
        streams = {}
        for name, listener in listeners.items():
            conn = stack.enter_context(listener.accept()[0])
            conn.settimeout(5)
            streams[name] = stack.enter_context(conn.makefile("rwb", buffering=0))
        uart, qtest, qmp = (streams[n] for n in ("uart", "qtest", "qmp"))

        def hardware(command):
            qtest.write(command.encode() + b"\n")
            result = qtest.readline().decode().split()
            if not result or result[0] != "OK":
                raise RuntimeError(f"{command}: {result}")
            return result[1:]

        def monitor(command):
            qmp.write(json.dumps({"execute": command}).encode() + b"\n")
            while True:
                reply = json.loads(qmp.readline())
                if "return" in reply:
                    return
                if "error" in reply:
                    raise RuntimeError(reply)

        def indicator(on):
            pins = int(hardware("readl 0x50000504")[0], 16)
            assert bool(pins & (1 << 13)) == on and pins & (1 << 4) == 0

        assert "QMP" in json.loads(qmp.readline())
        monitor("qmp_capabilities")
        expect(uart, "wakeframe microbit-v1", trace)
        expect(uart, "alarm=0", trace)
        expect(uart, "health=1", trace)
        hardware("set_irq_in /machine/nrf51 unnamed-gpio-in 2 0")
        expect(uart, "alarm=1", trace)
        indicator(True)
        hardware("set_irq_in /machine/nrf51 unnamed-gpio-in 2 -1")
        monitor("system_reset")
        expect(uart, "wakeframe microbit-v1", trace)
        expect(uart, "alarm=1", trace)
        indicator(True)
        uart.write(b"c")
        expect(uart, "alarm=0", trace)
        indicator(False)
        expect(uart, "health=1", trace)
        monitor("quit")
        vm.wait(timeout=5)
        if args.trace:
            args.trace.write_text("\n".join(trace) + "\n")
        print("PASS: boot, timer, contact input, LED, checkpoint recovery, UART reset and health agent")


if __name__ == "__main__":
    main()
