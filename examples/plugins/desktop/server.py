#!/usr/bin/env python3
"""The desktop MCP server: screenshot, move, click, type, key (`#1261`).

Every verb is a call to a program the machine either has or does not. That is the whole design: no
X protocol is spoken here, so a Wayland session is a different pair of programs rather than a
different plugin.

`screenshot` answers with an MCP `image` content item, which is what the agent can actually look at
(`#1261` made that possible); the other four answer with the one line a caller needs to know the
action landed, and with where to install the program when it did not.
"""

import base64
import json
import os
import shutil
import subprocess
import sys

# A picture past this is refused by the agent anyway (2 MiB); saying so here names the tool that did
# it rather than letting the agent's validator be the first to complain.
MAX_PICTURE_BYTES = 2 * 1024 * 1024


def display():
    """The display to act on, or the sentence that says why there is none."""
    if os.environ.get("DISPLAY"):
        return os.environ["DISPLAY"], None
    if os.environ.get("WAYLAND_DISPLAY"):
        return None, (
            "this is a Wayland session (WAYLAND_DISPLAY is set); the desktop tools speak X11 — "
            "`grim` and `wtype` are the Wayland pair, and this plugin does not drive them"
        )
    return None, "no DISPLAY is set, so there is no screen to act on"


def need(program, verb):
    path = shutil.which(program)
    if path is None:
        return None, (
            f"`{program}` is not installed, and `{verb}` needs it — "
            f"install it (Debian: apt install {program}) and try again"
        )
    return path, None


def run(argv, timeout=20):
    out = subprocess.run(argv, capture_output=True, timeout=timeout)
    if out.returncode != 0:
        raise RuntimeError(
            f"`{' '.join(argv)}` exited {out.returncode}: {out.stderr.decode('utf-8', 'replace').strip()}"
        )
    return out.stdout


def screenshot(args):
    disp, why = display()
    if why:
        raise RuntimeError(why)
    path, why = need("import", "screenshot")
    if why:
        raise RuntimeError(why)
    window = args.get("window")
    # `#1298`: the window name is data, not ImageMagick flags. One argv element, so a name with a
    # space stays a name and `-write /tmp/x.png` cannot smuggle in extra options.
    target = str(window) if window else "root"
    png = run([path, "-window", target, "png:-"])
    if len(png) > MAX_PICTURE_BYTES:
        raise RuntimeError(
            f"the screenshot is {len(png) // 1024} KiB, past the {MAX_PICTURE_BYTES // 1024} KiB a "
            "picture may be; ask for one window with `window` or shrink the screen"
        )
    return (
        [{"type": "text", "text": f"screenshot of {window or 'the screen'}, {len(png)} bytes"}],
        png,
    )


def xdo(args, argv, verb):
    disp, why = display()
    if why:
        raise RuntimeError(why)
    path, why = need("xdotool", verb)
    if why:
        raise RuntimeError(why)
    run([path, *argv])
    return ([{"type": "text", "text": f"{verb}: done"}], None)


def move(args):
    return xdo(args, ["mousemove", str(int(args["x"])), str(int(args["y"]))], "move")


def click(args):
    argv = ["click", str(args.get("button", 1))]
    if "x" in args and "y" in args:
        argv = ["mousemove", str(int(args["x"])), str(int(args["y"])), *argv]
    return xdo(args, argv, "click")


def typetext(args):
    return xdo(args, ["type", "--clearmodifiers", "--", str(args["text"])], "type")


def key(args):
    return xdo(args, ["key", "--clearmodifiers", str(args["key"])], "key")


TOOLS = {
    "screenshot": {
        "fn": screenshot,
        "description": (
            "Take a picture of the screen and look at it. Returns the picture itself, so you can "
            "describe what is on it before deciding what to click."
        ),
        "schema": {
            "type": "object",
            "properties": {
                "window": {
                    "type": "string",
                    "description": "A window id or title to capture instead of the whole screen.",
                }
            },
        },
    },
    "move": {
        "fn": move,
        "description": "Move the pointer to a pixel position in the last screenshot.",
        "schema": {
            "type": "object",
            "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}},
            "required": ["x", "y"],
        },
    },
    "click": {
        "fn": click,
        "description": "Click at a pixel position (or where the pointer already is).",
        "schema": {
            "type": "object",
            "properties": {
                "x": {"type": "integer"},
                "y": {"type": "integer"},
                "button": {"type": "integer", "description": "1 left, 2 middle, 3 right."},
            },
        },
    },
    "type": {
        "fn": typetext,
        "description": "Type text into whatever has the keyboard focus.",
        "schema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    "key": {
        "fn": key,
        "description": "Press a key or a combination, in xdotool's spelling: `Return`, `ctrl+l`.",
        "schema": {
            "type": "object",
            "properties": {"key": {"type": "string"}},
            "required": ["key"],
        },
    },
}


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def handle(msg):
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "desktop", "version": "0.1.0"},
                },
            }
        )
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "tools": [
                        {
                            "name": f"desktop_{name}",
                            "description": tool["description"],
                            "inputSchema": tool["schema"],
                        }
                        for name, tool in TOOLS.items()
                    ]
                },
            }
        )
    elif method == "tools/call":
        name = str(params.get("name", "")).removeprefix("desktop_")
        args = params.get("arguments") or {}
        tool = TOOLS.get(name)
        if tool is None:
            send(
                {
                    "jsonrpc": "2.0",
                    "id": mid,
                    "result": {
                        "content": [{"type": "text", "text": f"no tool named `{name}`"}],
                        "isError": True,
                    },
                }
            )
            return
        try:
            content, png = tool["fn"](args)
        except Exception as e:  # a sentence the model can act on, never a traceback
            send(
                {
                    "jsonrpc": "2.0",
                    "id": mid,
                    "result": {
                        "content": [{"type": "text", "text": str(e)}],
                        "isError": True,
                    },
                }
            )
            return
        if png is not None:
            content = content + [
                {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": base64.b64encode(png).decode("ascii"),
                }
            ]
        send({"jsonrpc": "2.0", "id": mid, "result": {"content": content}})
    elif mid is not None:
        send(
            {
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32601, "message": f"no method `{method}`"},
            }
        )


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            handle(json.loads(line))
        except json.JSONDecodeError:
            continue


if __name__ == "__main__":
    main()
