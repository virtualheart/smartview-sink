#!/usr/bin/env python3
"""SmartView GStreamer player helper.

Runs a GStreamer pipeline, detects black letterbox/pillarbox borders in the
decoded video (some phones send a portrait image centered inside a 1280x720
frame), crops those borders with `videocrop`, and resizes the video window to
fit the screen when the phone rotates.  The X11 sink keeps the content
aspect ratio correct whenever the user resizes the window.

Usage: gst-smart-player.py '<gst-launch pipeline description>'
The pipeline must contain a `videocrop name=smartcrop` element and a
`ximagesink name=smartsink` element.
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
            class XClassHint(ctypes.Structure):
                _fields_ = [("res_name", ctypes.c_void_p), ("res_class", ctypes.c_void_p)]
            self._XClassHint = XClassHint
            self.x.XGetClassHint.argtypes = [
                ctypes.c_void_p,
                ctypes.c_ulong,
                ctypes.POINTER(XClassHint),
            ]
            self.x.XGetClassHint.restype = ctypes.c_int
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
            # Closing the video window makes ximagesink draw once more into
            # the destroyed window; Xlib's default handler would abort the
            # process with BadDrawable before GStreamer can report the close
            # on its message bus.  Swallow async X draw errors here.
            handler_type = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)
            self._x_error_handler = handler_type(lambda _dpy, _ev: 0)
            self.x.XSetErrorHandler.argtypes = [handler_type]
            self.x.XSetErrorHandler.restype = ctypes.c_void_p
            self.x.XSetErrorHandler(self._x_error_handler)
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

    def _class(self, win):
        try:
            hint = self._XClassHint()
            if not self.x.XGetClassHint(self.dpy, win, ctypes.byref(hint)):
                return "", ""
            name = ctypes.string_at(hint.res_name).decode("utf-8", "replace") if hint.res_name else ""
            cls = ctypes.string_at(hint.res_class).decode("utf-8", "replace") if hint.res_class else ""
            if hint.res_name:
                self.x.XFree(hint.res_name)
            if hint.res_class:
                self.x.XFree(hint.res_class)
            return name, cls
        except Exception:
            return "", ""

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
                cls_name, cls_class = self._class(win)
                is_gst = (
                    "GStreamer" in cls_class
                    or "GStreamer" in cls_name
                    or "gst-launch" in name
                    or "gst-launch" in cls_name
                    or "ximagesink" in cls_name.lower()
                )
                if is_gst or name in ("OpenGL renderer", "SmartView Sink"):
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

    def window_alive(self, win):
        if not self.ok or not win:
            return False
        try:
            r = ctypes.c_ulong()
            x = ctypes.c_int()
            y = ctypes.c_int()
            w = ctypes.c_uint()
            h = ctypes.c_uint()
            bw = ctypes.c_uint()
            depth = ctypes.c_uint()
            return bool(
                self.x.XGetGeometry(
                    self.dpy,
                    win,
                    ctypes.byref(r),
                    ctypes.byref(x),
                    ctypes.byref(y),
                    ctypes.byref(w),
                    ctypes.byref(h),
                    ctypes.byref(bw),
                    ctypes.byref(depth),
                )
            )
        except Exception:
            return False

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
        self.history = []
        self.crop_now = None
        self.applied_crop = None
        self.applied = False
        self.fit_aspect = None
        self.fit_landscape = None
        self.last_aspect = None
        self.last_apply_time = 0.0
        self.last_fit_time = 0.0
        self.fit_pending = False
        self.idle_queued = False
        self.closing = False
        self.quit_code = 0

    def on_buffer(self, pad, info):
        self.frames += 1
        if self.closing:
            return Gst.PadProbeReturn.OK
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
                # Mostly dark, corrupt or transitional frame: keep the current crop.
                return Gst.PadProbeReturn.OK
            now = time.monotonic()
            self.history.append((now, bbox))
            cutoff = now - 2.4
            self.history = [(t, b) for t, b in self.history if t >= cutoff][-24:]
            self.maybe_apply_history(now, w, h)
        except Exception as exc:
            # Never break playback because border detection hiccuped.
            if self.frames < 30:
                log(f"crop probe: {exc}")
        return Gst.PadProbeReturn.OK

    def maybe_apply_history(self, now, w, h):
        # Require a consistent result over at least ~1 second and several
        # samples so packet-loss artifacts cannot make the crop/window jump.
        samples = [(t, b) for t, b in self.history if now - t <= 2.2]
        if len(samples) < 6:
            return
        if samples[-1][0] - samples[0][0] < 0.9:
            return
        coords = [[b[i] for _, b in samples] for i in range(4)]
        med = tuple(sorted(c)[len(c) // 2] for c in coords)
        close = [b for _, b in samples if all(abs(b[i] - med[i]) <= 18 for i in range(4))]
        if len(close) < max(5, int(0.7 * len(samples))):
            return
        crop = self.make_crop(med, w, h)
        if crop == self.applied_crop:
            return
        if now - self.last_apply_time < 0.8:
            return
        if self.applied_crop and all(abs(a - b) <= 12 for a, b in zip(crop, self.applied_crop)):
            return
        self.history.clear()
        self.last_apply_time = now
        self.queue_apply(crop, w, h)

    @staticmethod
    def _main_run(indices, max_gap=4):
        if not indices:
            return []
        best = [indices[0]]
        start = 0
        for i in range(1, len(indices)):
            if indices[i] - indices[i - 1] > max_gap + 1:
                if i - start > len(best):
                    best = indices[start:i]
                start = i
        if len(indices) - start > len(best):
            best = indices[start:]
        return best

    @staticmethod
    def detect_bbox(luma, w, h, stride, bytes_pp=1, y_off=0):
        # Sample a coarse grid and require a meaningful fraction of bright
        # pixels per column, then look for rows only inside the detected
        # content columns.  Single noise/artifact pixels in the black
        # pillarbox must not count as picture content.
        step_x = max(1, w // 160)
        step_y = max(1, h // 90)
        threshold = 34
        nx = len(range(0, w, step_x))
        ny = len(range(0, h, step_y))
        if nx < 8 or ny < 8:
            return None
        grid = []
        col_hits = [0] * nx
        for sy in range(0, h, step_y):
            base = sy * stride + y_off
            row = bytearray(nx)
            for ix, sx in enumerate(range(0, w, step_x)):
                if bytes_pp == 1:
                    val = luma[base + sx]
                else:
                    off = base + sx * bytes_pp
                    if y_off == 0 and bytes_pp == 4:
                        val = luma[off] | luma[off + 1] | luma[off + 2]
                    else:
                        val = luma[off]
                if val > threshold:
                    row[ix] = 1
                    col_hits[ix] += 1
            grid.append(row)
        total = sum(col_hits)
        # If almost everything is black (screen off, transition or badly
        # corrupted frame), don't guess a crop.
        if total < 0.035 * nx * ny:
            return None
        col_need = max(2, int(ny * 0.06))
        cols = SmartPlayer._main_run([i for i, c in enumerate(col_hits) if c >= col_need])
        if not cols:
            return None
        row_need = max(2, int(len(cols) * 0.035))
        rows = SmartPlayer._main_run(
            [iy for iy, row in enumerate(grid) if sum(row[ix] for ix in cols) >= row_need]
        )
        if not rows:
            return None
        left = cols[0] * step_x
        right = (cols[-1] + 1) * step_x
        top = rows[0] * step_y
        bottom = (rows[-1] + 1) * step_y
        # Never crop more than a sane border from the frame edges: this keeps
        # a mostly-black phone UI from being cropped down to a tiny icon.
        left = min(left, int(w * 0.42))
        right = max(right, w - int(w * 0.42))
        top = min(top, int(h * 0.12))
        bottom = max(bottom, h - int(h * 0.12))
        if right - left < w * 0.20 or bottom - top < h * 0.55:
            return None
        return (left, top, right, bottom)

    @staticmethod
    def make_crop(bbox, w, h):
        l, t, r, b = bbox
        # Pad the detected content by a couple of pixels to avoid cutting an edge.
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
            self.applied_crop = crop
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
        now = time.monotonic()
        landscape = aspect >= 1.0
        changed = self.fit_aspect is None or landscape != self.fit_landscape
        if self.fit_aspect and not changed:
            ratio = aspect / self.fit_aspect
            changed = ratio > 1.30 or ratio < 0.77
        if self.fit_aspect is not None and not changed:
            return
        if self.fit_aspect is not None and now - self.last_fit_time < 1.5:
            return
        self.fit_aspect = aspect
        self.fit_landscape = landscape
        self.last_fit_time = now
        self.fit_pending = True
        self.try_fit_pending()

    def try_fit_pending(self):
        if self.closing or not self.fit_pending:
            return
        if self.xid is None:
            self.xid = self.x11.find_video_window()
            if self.xid:
                self.x11.rename(self.xid)
        if self.xid is not None and self.fit_aspect:
            self.x11.fit_window(self.xid, self.fit_aspect)
            self.fit_pending = False

    def poll_window(self):
        if self.closing:
            return False
        if self.xid is None:
            self.xid = self.x11.find_video_window()
            if self.xid:
                self.x11.rename(self.xid)
                log("video window ready")
                self.try_fit_pending()
        elif not self.x11.window_alive(self.xid):
            # ximagesink does not always report a destroyed X window on its
            # bus; notice the window disappearing ourselves and tell the core.
            self.closing = True
            print("window was closed", file=sys.stderr, flush=True)
            self.quit_code = 42
            self.loop.quit()
            return False
        return True

    def on_bus_message(self, _bus, msg):
        mtype = msg.type
        if mtype == Gst.MessageType.ERROR:
            err, debug = msg.parse_error()
            text = f"{err.message}" if err else "unknown error"
            low = text.lower()
            closed = (
                ("window" in low and "clos" in low)
                or "quit requested" in low
                or "output window" in low
            )
            self.closing = True
            if closed:
                # Exit status 42 tells the Rust core that the user closed the
                # video window and that the whole sink should stop cleanly.
                print("window was closed", file=sys.stderr, flush=True)
                self.quit_code = 42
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
        self.closing = True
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
