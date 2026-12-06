#!/usr/bin/env python3
"""Lightweight Tinkerbell Smee mock HTTP server for QEMU virtual target tests.

Serves realistic Smee-style iPXE scripts (including chain --autofree, typed set
variables, line continuations, :label/goto/iseq retry loops) and static kernel
+ initrd files for both generic Linux and Talos Linux targets.
"""

import argparse
import http.server
import os
import socketserver
import sys


def make_handler(target: str, arch: str, asset_dir: str, bind_port: int):
    console = "ttyAMA0,115200 earlycon=pl011,0x09000000" if arch == "aarch64" else "ttyS0,115200 earlycon=uart8250,io,0x3f8,115200n8"

    class SmeeHandler(http.server.SimpleHTTPRequestHandler):
        def translate_path(self, path: str) -> str:
            rel = path.lstrip("/").split("?", 1)[0]
            return os.path.join(asset_dir, rel)

        def log_message(self, fmt: str, *args) -> None:
            sys.stderr.write(f"[mock-smee] {self.address_string()} - {fmt % args}\n")
            sys.stderr.flush()

        def do_GET(self) -> None:
            clean = self.path.split("?", 1)[0]
            base = f"http://10.0.2.2:{bind_port}"

            if clean == "/auto.ipxe":
                body = (
                    "#!ipxe\n"
                    "echo Chaining from Smee entry script...\n"
                    f"chain --autofree {base}/${{mac}}/hook.ipxe\n"
                )
                self._send_text(body)
                return

            if clean.endswith("/hook.ipxe"):
                if target == "generic":
                    body = (
                        "#!ipxe\n"
                        "echo Loading Smee-style Generic Linux iPXE script...\n"
                        f"set download-url {base}\n"
                        "set kernel generic-vmlinuz\n"
                        "set initrd generic-initrd.img\n"
                        "set retries:int32 3\n"
                        "set idx:int32 0\n"
                        ":retry_kernel\n"
                        "kernel ${download-url}/${kernel} \\\n"
                        f"console={console} softbmc.target=generic-linux \\\n"
                        "loglevel=4 && goto load_initrd || iseq ${idx} ${retries} && goto err || inc idx ; goto retry_kernel\n"
                        ":load_initrd\n"
                        "initrd ${download-url}/${initrd} && goto do_boot || goto err\n"
                        ":do_boot\n"
                        "boot\n"
                        ":err\n"
                        "imgfree\n"
                        "exit\n"
                    )
                elif target == "talos":
                    kname = "vmlinuz-arm64" if arch == "aarch64" else "vmlinuz-amd64"
                    iname = "initramfs-arm64.xz" if arch == "aarch64" else "initramfs-amd64.xz"
                    body = (
                        "#!ipxe\n"
                        "echo Loading Smee-style Talos Linux iPXE script...\n"
                        f"set download-url {base}\n"
                        f"set kernel {kname}\n"
                        f"set initrd {iname}\n"
                        "set retries:int32 3\n"
                        "set idx:int32 0\n"
                        ":retry_kernel\n"
                        "kernel ${download-url}/${kernel} \\\n"
                        f"talos.platform=metal console={console} init_on_alloc=1 slab_nomerge \\\n"
                        "pti=on printk.devkmsg=on && goto load_initrd || iseq ${idx} ${retries} && goto err || inc idx ; goto retry_kernel\n"
                        ":load_initrd\n"
                        "initrd ${download-url}/${initrd} && goto do_boot || goto err\n"
                        ":do_boot\n"
                        "boot\n"
                        ":err\n"
                        "imgfree\n"
                        "exit\n"
                    )
                else:
                    self.send_error(404, f"Unknown target: {target}")
                    return

                self._send_text(body)
                return

            super().do_GET()

        def _send_text(self, text: str) -> None:
            data = text.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    return SmeeHandler


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", choices=["generic", "talos"], required=True)
    parser.add_argument("--arch", choices=["aarch64", "x86_64"], required=True)
    parser.add_argument("--asset-dir", required=True)
    parser.add_argument("--port", type=int, default=18080)
    args = parser.parse_args()

    socketserver.TCPServer.allow_reuse_address = True
    handler = make_handler(args.target, args.arch, args.asset_dir, args.port)
    with socketserver.TCPServer(("127.0.0.1", args.port), handler) as httpd:
        sys.stderr.write(
            f"[mock-smee] listening on 127.0.0.1:{args.port} target={args.target} arch={args.arch} assets={args.asset_dir}\n"
        )
        sys.stderr.flush()
        httpd.serve_forever()


if __name__ == "__main__":
    main()
