#!/usr/bin/env python3
"""SmartView GStreamer player helper.

Runs a GStreamer pipeline, detects black letterbox/pillarbox borders in the
decoded video (some phones send a portrait image centered inside a 1280x720
frame), crops those borders with `videocrop`, and resizes the video window to
fit the screen when the phone rotates.  A normal `glimagesink` keeps the
content aspect ratio correct whenever the user resizes the window.

Usage: gst-smart-player.py '<gst-launch pipeline description>'
The pipeline must contain a `videocrop name=smartcrop` element and a
`glimagesink name=smartsink` element.
"""

import ctypes
import ctypes.util
import os
import signal
import sys
import time

import gi

gi.require_version("Gst", "1.0")
gi.require_version("GstVideo", "1.0")
from gi.repository import GLib, Gst, GstVideo  # noqa: E402


def log(msg):
    print(f"[smartplayer] {msg}", file=sys.stderr, flush=True)


class X11:
    """Tiny ctypes wrapper: find, rename and resize the GL video window."""

    def __init__(self):
        self.ok = False
        self.dpy = None
        try:
            name = ctypes.util.find_library("X11") or "libX11.so.6"
            self.x = ctypes.CDLL(name)
            self.x.XOpenDisplay.argtypes = [ctypes.c_char_p]
            self.x.XOpenDisplay.restype = ctypes.c_void_p
            self.x.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
            self.x.XDefaultRootWindow.restype = ctypes.c_ulong
            self.x.XDefaultScreen.argtypes = [ctypes.c_void_p]
            self.x.XDefaultScreen.restype = ctypes.c_int
            self.x.XDisplayWidth.argtypes = [ctypes.c_void_p, ctypes.c_int]
            self.x.XDisplayWidth.restype = ctypes.c_int
            self.x.XDisplayHeight.argtypes = [ctypes.c_void_p, ctypes.c_int]
            self.x.XDisplayHeight.restype = ctypes.c_int
            self.x.XQueryTree.argtypes = [
                ctypes.c_void_p,
                ctypes.c_ulong,
                ctypes.POINTER(ctypes.c_ulong),
                ctypes.POINTER(ctypes.c_ulong),
                ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
                ctypes.POINTER(ctypes.c_uint),
            ]
            self.x.XQueryTree.restype = ctypes.c_int
            self.x.XFetchName.argtypes = [
                ctypes.c_void_p,
                ctypes.c_ulong,
                ctypes.POINTER(ctypes.c_char_p),
            ]
            self.x.XFetchName.restype = ctypes.c_int
            self.x.XFree.argtypes = [ctypes.c_void_p]
            self.x.XGetGeometry.argtypes = [
                ctypes.c_void_p,
                ctypes.c_ulong,
                ctypes.POINTER(ctypes.c_ulong),
                ctypes.POINTER(ctypes.c_int),
                ctypes.POINTER(ctypes.c_int),
                ctypes.POINTER(ctypes.c_uint),
                ctypes.POINTER(ctypes.c_uint),
                ctypes.POINTER(ctypes.c_uint),
                ctypes.POINTER(ctypes.c_uint),
            ]
            self.x.XGetGeometry.restype = ctypes.c_int
            self.x.XMoveResizeWindow.argtypes = [
                ctypes.c_void_p,
                ctypes.c_ulong,
                ctypes.c_int,
                ctypes.c_int,
                ctypes.c_uint,
                ctypes.c_uint,
            ]
            self.x.XMoveResizeWindow.restype = ctypes.c_int
            self.x.XStoreName.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_char_p]
            self.x.XStoreName.restype = ctypes.c_int
            self.x.XFlush.argtypes = [ctypes.c_void_p]
            self.x.XFlush.restype = ctypes.c_int
            self.dpy = self.x.XOpenDisplay(None)
            self.ok = bool(self.dpy)
        except Exception as exc:  # pragma: no cover - best effort only
            log(f"X11 unavailable, window auto-fit disabled: {exc}")

    def _children(self, win):
        root = ctypes.c_ulong()
        parent = ctypes.c_ulong()
        children = ctypes.POINTER(ctypes.c_ulong)()
        n = ctypes.c_uint()
        if not self.x.XQueryTree(
            self.dpy, win, ctypes.byref(root), ctypes.byref(parent), ctypes.byref(children), ctypes.byref(n)
        ):
            return []
        out = [children[i] for i in range(n.value)]
        if children:
            self.x.XFree(children)
        return out

    def _name(self, win):
        name = ctypes.c_char_p()
        if self.x.XFetchName(self.dpy, win, ctypes.byref(name)) and name.value:
            text = name.value.decode("utf-8", "replace")
            self.x.XFree(name)
            return text
        return ""

    def find_video_window(self):
        if not self.ok:
            return None
        root = self.x.XDefaultRootWindow(self.dpy)
        stack = [root]
        seen = 0
        while stack and seen < 2000:
            win = stack.pop()
            seen += 1
            try:
                name = self._name(win)
                if name in ("OpenGL renderer", "SmartView Sink") or "gst-launch" in name:
                    r = ctypes.c_ulong()
                    x = ctypes.c_int()
                    y = ctypes.c_int()
                    w = ctypes.c_uint()
                    h = ctypes.c_uint()
                    bw = ctypes.c_uint()
                    depth = ctypes.c_uint()
                    if self.x.XGetGeometry(
                        self.dpy,
                        win,
                        ctypes.byref(r),
                        ctypes.byref(x),
                        ctypes.byref(y),
                        ctypes.byref(w),
                        ctypes.byref(h),
                        ctypes.byref(bw),
                        ctypes.byref(depth),
                    ) and w.value > 40 and h.value > 40:
                        return win
                stack.extend(self._children(win))
            except Exception:
                continue
        return None

    def rename(self, win, title="SmartView Sink"):
        if not self.ok or not win:
            return
        try:
            self.x.XStoreName(self.dpy, win, title.encode())
            self.x.XFlush(self.dpy)
        except Exception:
            pass

    def fit_window(self, win, aspect):
        if not self.ok or not win or aspect <= 0:
            return
        try:
            screen = self.x.XDefaultScreen(self.dpy)
            sw = self.x.XDisplayWidth(self.dpy, screen)
            sh = self.x.XDisplayHeight(self.dpy, screen)
            # Leave room for the desktop panel and window title bar.
            max_w = max(320, sw - 60)
            max_h = max(240, sh - 80)
            if aspect >= 1.0:
                w = min(max_w, int(round(max_h * aspect)))
                h = int(round(w / aspect))
                if h > max_h:
                    h = max_h
                    w = int(round(h * aspect))
            else:
                h = min(max_h, int(round(max_w / aspect)))
                w = int(round(h * aspect))
                if w > max_w:
                    w = max_w
                    h = int(round(w / aspect))
            w = max(160, int(w))
            h = max(160, int(h))
            x = max(0, (sw - w) // 2)
            y = max(0, (sh - h) // 2)
            self.x.XMoveResizeWindow(self.dpy, win, x, y, w, h)
            self.x.XFlush(self.dpy)
            log(f"window fit -> {w}x{h}+{x}+{y} (aspect {aspect:.3f})")
        except Exception as exc:
            log(f"window fit failed: {exc}")


class SmartPlayer:
    def __init__(self, desc):
        self.pipeline = Gst.parse_launch(desc)
        self.crop = self.pipeline.get_by_name("smartcrop")
        self.sink = self.pipeline.get_by_name("smartsink")
        if self.crop is None or self.sink is None:
            raise RuntimeError("pipeline needs videocrop name=smartcrop and glimagesink name=smartsink")
        self.x11 = X11()
        self.xid = None
        self.frames = 0
        self.pending = None
        self.stable = 0
        self.crop_now = None
        self.applied = False
        self.fit_aspect = None
        self.fit_landscape = None
        self.last_aspect = None
        self.idle_queued = False
        self.quit_code = 0

    def on_buffer(self, pad, info):
        self.frames += 1
        # Inspect roughly 6 frames per second: plenty for orientation/borders.
        if self.frames % 5 != 1:
            return Gst.PadProbeReturn.OK
        try:
            buf = info.get_buffer()
            caps = pad.get_current_caps()
            if buf is None or caps is None:
                return Gst.PadProbeReturn.OK
            vi = GstVideo.VideoInfo.new_from_caps(caps)
            ok, frame = GstVideo.VideoFrame.map(vi, buf, Gst.MapFlags.READ)
            if not ok:
                return Gst.PadProbeReturn.OK
            try:
                fi = frame.info
                w, h = fi.width, fi.height
                stride = fi.stride[0]
                offset = fi.offset[0]
                st = caps.get_structure(0)
                fmt = st.get_string("format") if st is not None else ""
                if fmt in (
                    "I420", "YV12", "NV12", "NV21", "I420_10LE", "I420_10BE",
                    "Y42B", "Y444", "GRAY8", "GRAY16_LE", "GRAY16_BE",
                ):
                    bytes_pp, y_off = 1, 0
                elif fmt == "AYUV":
                    bytes_pp, y_off = 4, 1
                elif fmt in ("RGBA", "ABGR", "ARGB", "BGRA", "RGBx", "BGRx", "xRGB", "xBGR"):
                    bytes_pp, y_off = 4, 0
                else:
                    return Gst.PadProbeReturn.OK
                if w < 32 or h < 32 or stride < w * bytes_pp:
                    return Gst.PadProbeReturn.OK
                luma = buf.extract_dup(offset, stride * h)
            finally:
                frame.unmap()
            if len(luma) < stride * h:
                return Gst.PadProbeReturn.OK
            bbox = self.detect_bbox(luma, w, h, stride, bytes_pp, y_off)
            if bbox is None:
                self.pending = None
                self.stable = 0
                return Gst.PadProbeReturn.OK
            if self.pending is not None and all(abs(a - b) <= 10 for a, b in zip(bbox, self.pending)):
                self.stable += 1
            else:
                self.pending = bbox
                self.stable = 1
            if self.stable >= 3:
                self.queue_apply(self.make_crop(bbox, w, h), w, h)
        except Exception as exc:
            # Never break playback because border detection hiccuped.
            if self.frames < 30:
                log(f"crop probe: {exc}")
        return Gst.PadProbeReturn.OK

    @staticmethod
    def detect_bbox(luma, w, h, stride, bytes_pp=1, y_off=0):
        step_x = max(1, w // 160)
        step_y = max(1, h // 90)
        threshold = 34
        left, right = w, -1
        top, bottom = h, -1
        for sy in range(0, h, step_y):
            base = sy * stride
            row_start = base + y_off
            row_end = base + w * bytes_pp
            row = luma[row_start:row_end]
            if not row:
                continue
            row_left = None
            row_right = None
            if bytes_pp == 1:
                for sx in range(0, w, step_x):
                    if row[sx] > threshold:
                        if row_left is None:
                            row_left = sx
                        row_right = sx
            else:
                for sx in range(0, w, step_x):
                    off = sx * bytes_pp
                    # For packed RGB(A), treat any strong channel as content.
                    if y_off == 0 and bytes_pp == 4:
                        val = row[off] | row[off + 1] | row[off + 2]
                    else:
                        val = row[off]
                    if val > threshold:
                        if row_left is None:
                            row_left = sx
                        row_right = sx
            if row_left is not None:
                if row_left < left:
                    left = row_left
                if row_right > right:
                    right = row_right
                if sy < top:
                    top = sy
                bottom = sy
        if right < left or bottom < top:
            return None
        # Convert sampled pixel coordinates to exclusive rectangle bounds.
        return (
            max(0, left - step_x),
            max(0, top - step_y),
            min(w, right + step_x + 1),
            min(h, bottom + step_y + 1),
        )

    @staticmethod
    def make_crop(bbox, w, h):
        l, t, r, b = bbox
        # Pad the detected content by a few pixels to avoid cutting an edge.
        l = max(0, l - 2)
        t = max(0, t - 2)
        r = min(w, r + 2)
        b = min(h, b + 2)
        # Ignore tiny borders (compression noise at frame edges).
        if l < 12:
            l = 0
        if w - r < 12:
            r = w
        if t < 12:
            t = 0
        if h - b < 12:
            b = h
        # I420 crops need even values in every direction.
        l &= ~1
        t &= ~1
        r = min(w, (r + 1) & ~1)
        b = min(h, (b + 1) & ~1)
        if r - l < 16 or b - t < 16:
            return (0, 0, 0, 0)
        return (l, t, w - r, h - b)

    def queue_apply(self, crop, w, h):
        if crop == self.crop_now and self.applied:
            return
        self.crop_now = crop
        if not self.idle_queued:
            self.idle_queued = True
            GLib.idle_add(self.apply_crop, crop, w, h)

    def apply_crop(self, crop, w, h):
        self.idle_queued = False
        if crop != self.crop_now:
            return False
        left, top, right, bottom = crop
        try:
            self.crop.set_property("left", left)
            self.crop.set_property("top", top)
            self.crop.set_property("right", right)
            self.crop.set_property("bottom", bottom)
            self.applied = True
            out_w = w - left - right
            out_h = h - top - bottom
            aspect = out_w / out_h if out_h else w / h
            self.last_aspect = aspect
            log(
                f"content crop: full={w}x{h} -> {out_w}x{out_h} "
                f"(l={left} t={top} r={right} b={bottom}, aspect {aspect:.3f})"
            )
            self.maybe_fit(aspect)
        except Exception as exc:
            log(f"applying crop failed: {exc}")
        return False

    def maybe_fit(self, aspect):
        landscape = aspect >= 1.0
        changed = self.fit_aspect is None or landscape != self.fit_landscape
        if self.fit_aspect and not changed:
            ratio = aspect / self.fit_aspect
            changed = ratio > 1.30 or ratio < 0.77
        if self.fit_aspect is not None and not changed:
            return
        self.fit_aspect = aspect
        self.fit_landscape = landscape
        self.fit_pending = True
        self.try_fit_pending()

    def try_fit_pending(self):
        if not getattr(self, "fit_pending", False):
            return
        if self.xid is None:
            self.xid = self.x11.find_video_window()
            if self.xid:
                self.x11.rename(self.xid)
        if self.xid is not None and self.fit_aspect:
            self.x11.fit_window(self.xid, self.fit_aspect)
            self.fit_pending = False

    def poll_window(self):
        if self.xid is None:
            self.xid = self.x11.find_video_window()
            if self.xid:
                self.x11.rename(self.xid)
                log("video window ready")
                self.try_fit_pending()
        return True

    def on_bus_message(self, _bus, msg):
        mtype = msg.type
        if mtype == Gst.MessageType.ERROR:
            err, debug = msg.parse_error()
            text = f"{err.message}" if err else "unknown error"
            low = text.lower()
            if "window" in low and "clos" in low:
                print("window was closed", file=sys.stderr, flush=True)
            else:
                detail = f" ({debug})" if debug else ""
                print(f"ERROR: {text}{detail}", file=sys.stderr, flush=True)
            self.quit_code = 1
            self.loop.quit()
        elif mtype == Gst.MessageType.EOS:
            self.quit_code = 0
            self.loop.quit()

    def run(self):
        sinkpad = self.crop.get_static_pad("sink")
        sinkpad.add_probe(Gst.PadProbeType.BUFFER, self.on_buffer)

        bus = self.pipeline.get_bus()
        bus.add_signal_watch()
        bus.connect("message", self.on_bus_message)
        self.loop = GLib.MainLoop()
        GLib.timeout_add(200, self.poll_window)

        def stop(_sig, _frame):
            GLib.idle_add(self.shutdown)

        signal.signal(signal.SIGINT, stop)
        signal.signal(signal.SIGTERM, stop)

        self.pipeline.set_state(Gst.State.PLAYING)
        self.loop.run()
        self.pipeline.set_state(Gst.State.NULL)
        return self.quit_code

    def shutdown(self):
        self.pipeline.set_state(Gst.State.NULL)
        self.loop.quit()
        return False


def main():
    if len(sys.argv) < 2:
        print(f"usage: {sys.argv[0]} '<pipeline description>'", file=sys.stderr)
        return 2
    Gst.init(None)
    try:
        player = SmartPlayer(sys.argv[1])
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr, flush=True)
        return 2
    return player.run()


if __name__ == "__main__":
    sys.exit(main())
