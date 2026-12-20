#!/usr/bin/env python3
"""Tiny X11 automation helper (python-xlib + XTEST) for the nested test display.

  xt.py shot out.png            screenshot of the root window
  xt.py tree                    list mapped top-level windows with geometry
  xt.py move x y
  xt.py click x y [button]
  xt.py dblclick x y
  xt.py drag x1 y1 x2 y2 [hold_ms]   press at 1, glide to 2, release
  xt.py type "text"
  xt.py key Return|Tab|Escape|...   (keysym name; "ctrl+a" style combos allowed)
"""
import os, sys, time
from Xlib import X, XK, display
from Xlib.ext import xtest

d = display.Display(os.environ.get("E2E_DISPLAY", ":77"))
root = d.screen().root

def sync(t=0.03):
    d.sync(); time.sleep(t)

def move(x, y):
    xtest.fake_input(d, X.MotionNotify, x=int(x), y=int(y)); sync(0.012)

def button(b, down):
    xtest.fake_input(d, X.ButtonPress if down else X.ButtonRelease, b); sync()

def glide(x1, y1, x2, y2, steps=40, dt=0.012):
    for i in range(1, steps + 1):
        move(x1 + (x2 - x1) * i / steps, y1 + (y2 - y1) * i / steps); time.sleep(dt)

def shot(out):
    from PIL import Image
    g = root.get_geometry()
    img = root.get_image(0, 0, g.width, g.height, X.ZPixmap, 0xffffffff)
    Image.frombytes("RGB", (g.width, g.height), img.data, "raw", "BGRX").save(out)
    print("wrote", out, g.width, g.height)

def tree():
    def walk(w, depth=0):
        try:
            attrs = w.get_attributes(); g = w.get_geometry()
        except Exception:
            return
        if attrs.map_state == X.IsViewable and depth <= 2:
            name = None
            try: name = w.get_wm_name()
            except Exception: pass
            t = w.translate_coords(root, 0, 0)
            if name or depth == 1:
                print("  " * depth + f"0x{w.id:x} {g.width}x{g.height} at ({-t.x},{-t.y}) name={name!r}")
        try:
            for c in w.query_tree().children: walk(c, depth + 1)
        except Exception: pass
    walk(root)

def key(spec):
    parts = spec.split("+"); mods = parts[:-1]; k = parts[-1]
    modmap = {"ctrl": "Control_L", "shift": "Shift_L", "alt": "Alt_L"}
    codes = [d.keysym_to_keycode(XK.string_to_keysym(modmap[m])) for m in mods]
    ks = XK.string_to_keysym(k)
    if ks == 0: raise SystemExit(f"unknown keysym {k}")
    kc = d.keysym_to_keycode(ks)
    for c in codes: xtest.fake_input(d, X.KeyPress, c); sync(0.01)
    xtest.fake_input(d, X.KeyPress, kc); sync(0.01)
    xtest.fake_input(d, X.KeyRelease, kc); sync(0.01)
    for c in reversed(codes): xtest.fake_input(d, X.KeyRelease, c); sync(0.01)

SPECIAL = {" ": "space", ".": "period", "-": "minus", "_": "underscore", "/": "slash", ":": "colon", "@": "at", "!": "exclam", ",": "comma", "#": "numbersign", "=": "equal", "?": "question", "'": "apostrophe"}
def type_text(s):
    for ch in s:
        name = SPECIAL.get(ch, ch)
        ks = XK.string_to_keysym(name)
        kc = d.keysym_to_keycode(ks)
        # does this keysym need shift on this keymap?
        shift = d.keycode_to_keysym(kc, 0) != ks
        sc = d.keysym_to_keycode(XK.XK_Shift_L)
        if shift: xtest.fake_input(d, X.KeyPress, sc); sync(0.005)
        xtest.fake_input(d, X.KeyPress, kc); sync(0.005)
        xtest.fake_input(d, X.KeyRelease, kc); sync(0.005)
        if shift: xtest.fake_input(d, X.KeyRelease, sc); sync(0.005)
        time.sleep(0.01)

cmd = sys.argv[1]; a = sys.argv[2:]
if cmd == "shot": shot(a[0])
elif cmd == "tree": tree()
elif cmd == "move": move(int(a[0]), int(a[1]))
elif cmd == "click":
    b = int(a[2]) if len(a) > 2 else 1
    move(int(a[0]), int(a[1])); time.sleep(0.08); button(b, True); time.sleep(0.05); button(b, False)
elif cmd == "dblclick":
    move(int(a[0]), int(a[1])); time.sleep(0.08)
    for _ in range(2): button(1, True); time.sleep(0.04); button(1, False); time.sleep(0.06)
elif cmd == "drag":
    x1, y1, x2, y2 = map(int, a[:4]); hold = (int(a[4]) if len(a) > 4 else 600) / 1000
    move(x1, y1); time.sleep(0.15); button(1, True); time.sleep(0.25)
    # leave the icon slowly so the source toolkit starts a drag
    glide(x1, y1, x1 + 12, y1 + 12, steps=8, dt=0.03)
    glide(x1 + 12, y1 + 12, x2, y2, steps=50, dt=0.015)
    # dwell + jiggle over the target so XdndPosition/status round-trips complete
    for i in range(10):
        move(x2 + (i % 2) * 3, y2 + (i % 2) * 2); time.sleep(hold / 10)
    button(1, False); time.sleep(0.3)
elif cmd == "type": type_text(a[0])
elif cmd == "key": key(a[0])
else: raise SystemExit(__doc__)
d.sync()
