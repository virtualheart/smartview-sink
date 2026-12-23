#!/usr/bin/env python3
"""SmartView GStreamer player helper.

Runs a GStreamer pipeline, detects black letterbox/pillarbox borders in the
decoded video (some phones send a portrait image centered inside a 1280x720
frame) and crops those borders with `videocrop`.  The window is fitted to the
screen once when playback starts; after that its size belongs to the user and
is never changed automatically.  The helper drives `videoscale` + `videobox`
so the picture is always scaled into the current window with its aspect ratio
preserved (letterbox/pillarbox), including manual window resizes and content
orientation changes.

Usage: gst-smart-player.py '<gst-launch pipeline description>'
The pipeline must contain `videocrop name=smartcrop`, `videoscale`,
`capsfilter name=scalecaps`, `videobox name=smartbox`,
`capsfilter name=boxcaps`, and `ximagesink name=smartsink`.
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

    def window_size(self, win):
        if not self.ok or not win:
            return None
        try:
            r = ctypes.c_ulong()
            x = ctypes.c_int()
            y = ctypes.c_int()
            w = ctypes.c_uint()
            h = ctypes.c_uint()
            bw = ctypes.c_uint()
            depth = ctypes.c_uint()
            ok = self.x.XGetGeometry(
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
            if not ok or w.value == 0 or h.value == 0:
                return None
            return (int(w.value), int(h.value))
        except Exception:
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
            # Keep client dimensions even: the software scaler outputs I420.
            w = max(160, int(w) & ~1)
            h = max(160, int(h) & ~1)
            x = max(0, (sw - w) // 2)
            y = max(0, (sh - h) // 2)
            self.x.XMoveResizeWindow(self.dpy, win, x, y, w, h)
            self.x.XFlush(self.dpy)
            log(f"window fit -> {w}x{h}+{x}+{y} (aspect {aspect:.3f})")
            return (w, h)
        except Exception as exc:
            log(f"window fit failed: {exc}")
            return None


# Translation table mapping luma bytes > 34 to 1 and <= 34 to 0 in C.
_LUMA_THRESHOLD = 34
_LUMA_TABLE = bytes(1 if i > _LUMA_THRESHOLD else 0 for i in range(256))


class SmartPlayer:
    def __init__(self, desc):
        self.pipeline = Gst.parse_launch(desc)
        self.crop = self.pipeline.get_by_name("smartcrop")
        self.sink = self.pipeline.get_by_name("smartsink")
        if self.crop is None or self.sink is None:
            raise RuntimeError("pipeline needs videocrop name=smartcrop and ximagesink name=smartsink")
        self.scalecaps = self.pipeline.get_by_name("scalecaps")
        self.smartbox = self.pipeline.get_by_name("smartbox")
        self.boxcaps = self.pipeline.get_by_name("boxcaps")
        self.smartpost = self.pipeline.get_by_name("smartpost")
        self.hw_post_mode = (
            self.smartpost is not None
            and self.boxcaps is not None
            and self.smartbox is None
        )
        self.scale_mode = (
            self.hw_post_mode
            or (
                self.scalecaps is not None
                and self.smartbox is not None
                and self.boxcaps is not None
            )
        )
        if self.scale_mode:
            # The pipeline already scales/letterboxes frames to the exact
            # window size; the sink only displays them 1:1.
            self.sink.set_property("force-aspect-ratio", False)
        self.x11 = X11()
        self.xid = None
        self.frames = 0
        self.probe_every = 5
        self.stable_probes = 0
        self.playing_reported = False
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
        self.auto_fit_done = False
        self.applied_aspect = None
        self.idle_queued = False
        self.closing = False
        self.quit_code = 0
        self.content_size = None
        self.scale_key = None
        self.scale_pending = None
        self.scale_pending_client = None
        self.scale_probe_pad = None
        self.scale_probe_id = None
        self.applied_window_size = None
        self.window_candidate = None
        self.window_candidate_count = 0
        self.scale_idle = False

    def on_buffer(self, pad, info):
        self.frames += 1
        if self.closing:
            return Gst.PadProbeReturn.OK
        # Adaptive rate: probe every 5th frame (~6 fps) during startup or when
        # borders may be changing, and relax to every 15th frame (~2 fps) once
        # the window fit and crop are stable.
        if self.frames % self.probe_every != 1:
            return Gst.PadProbeReturn.OK
        try:
            buf = info.get_buffer()
            caps = pad.get_current_caps()
            if buf is None or caps is None:
                return Gst.PadProbeReturn.OK
            vi = GstVideo.VideoInfo.new_from_caps(caps)
            w, h = vi.width, vi.height
            stride = vi.stride[0]
            offset = vi.offset[0]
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
            needed = stride * h
            ok, mapinfo = buf.map(Gst.MapFlags.READ)
            if not ok:
                return Gst.PadProbeReturn.OK
            try:
                data = mapinfo.data
                if len(data) < offset + needed:
                    return Gst.PadProbeReturn.OK
                if offset == 0 and len(data) == needed:
                    luma = data
                else:
                    luma = data[offset : offset + needed]
                bbox = self.detect_bbox(luma, w, h, stride, bytes_pp, y_off)
            finally:
                buf.unmap(mapinfo)
            if bbox is None:
                # Mostly dark, corrupt or transitional frame: keep the current crop.
                return Gst.PadProbeReturn.OK
            now = time.monotonic()
            # Track stability to throttle steady-state probing.
            if self.auto_fit_done and self.applied_crop is not None:
                cand_crop = self.make_crop(bbox, w, h)
                if all(abs(a - b) <= 12 for a, b in zip(cand_crop, self.applied_crop)):
                    self.stable_probes += 1
                    if self.stable_probes >= 6:
                        self.probe_every = 15
                else:
                    # Potential orientation/border change: sample faster again.
                    self.stable_probes = 0
                    self.probe_every = 5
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
        min_samples = 6 if self.probe_every <= 5 else 4
        if len(samples) < min_samples:
            return
        if samples[-1][0] - samples[0][0] < 0.9:
            return
        coords = [[b[i] for _, b in samples] for i in range(4)]
        med = tuple(sorted(c)[len(c) // 2] for c in coords)
        close = [b for _, b in samples if all(abs(b[i] - med[i]) <= 18 for i in range(4))]
        if len(close) < max(3, int(0.7 * len(samples))):
            return
        crop = self.make_crop(med, w, h)
        if crop == self.applied_crop:
            return
        if now - self.last_apply_time < 0.8:
            return
        if self.applied_crop and all(abs(a - b) <= 12 for a, b in zip(crop, self.applied_crop)):
            return
        out_w = w - crop[0] - crop[2]
        out_h = h - crop[1] - crop[3]
        if out_w <= 0 or out_h <= 0:
            return
        new_aspect = out_w / out_h
        if self.applied_aspect is not None:
            # Ignore small aspect refinements (dark scenes, compression noise
            # at video borders); otherwise they make the picture jump/scale
            # several percent during playback for no visible benefit.
            same_orientation = (new_aspect >= 1.0) == (self.applied_aspect >= 1.0)
            if same_orientation:
                ratio = new_aspect / self.applied_aspect
                if 0.90 <= ratio <= (1.0 / 0.90):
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
        threshold = _LUMA_THRESHOLD
        nx = (w + step_x - 1) // step_x
        ny = (h + step_y - 1) // step_y
        if nx < 8 or ny < 8:
            return None
        grid = []
        col_hits = [0] * nx
        if bytes_pp == 1 and y_off == 0:
            # Fast path for I420/NV12/YV12: C-level stride slice + translate.
            trans = _LUMA_TABLE
            for sy in range(0, h, step_y):
                base = sy * stride
                sample = bytes(luma[base : base + w : step_x])
                if max(sample) <= threshold:
                    grid.append(None)
                    continue
                trow = sample.translate(trans)
                grid.append(trow)
                for ix in range(len(trow)):
                    if trow[ix]:
                        col_hits[ix] += 1
        else:
            for sy in range(0, h, step_y):
                base = sy * stride + y_off
                row = bytearray(nx)
                for ix, sx in enumerate(range(0, w, step_x)):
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
        c0, c1 = cols[0], cols[-1] + 1
        row_need = max(2, int((c1 - c0) * 0.035))
        rows = SmartPlayer._main_run(
            [
                iy
                for iy, row in enumerate(grid)
                if row is not None and sum(row[c0:c1]) >= row_need
            ]
        )
        if not rows:
            return None
        left = c0 * step_x
        right = c1 * step_x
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
            self.applied_aspect = aspect
            self.content_size = (out_w, out_h)
            log(
                f"content crop: full={w}x{h} -> {out_w}x{out_h} "
                f"(l={left} t={top} r={right} b={bottom}, aspect {aspect:.3f})"
            )
            if not self.maybe_fit(aspect) and self.xid is not None and self.scale_mode:
                size = self.x11.window_size(self.xid)
                if size:
                    self.update_render_size(size[0], size[1], force=True)
        except Exception as exc:
            log(f"applying crop failed: {exc}")
        return False

    def maybe_fit(self, aspect):
        # Fit the window once, on the first detected content.  After that the
        # user owns the window size: content orientation/aspect changes only
        # change how the picture is letterboxed inside that window, never the
        # window geometry (which would interrupt whatever they are watching).
        if self.auto_fit_done:
            return False
        if self.fit_pending:
            self.fit_aspect = aspect
            self.try_fit_pending()
            return True
        self.fit_aspect = aspect
        self.fit_landscape = aspect >= 1.0
        self.last_fit_time = time.monotonic()
        self.fit_pending = True
        self.try_fit_pending()
        return True

    def update_render_size(self, win_w, win_h, force=False):
        if not self.scale_mode or self.content_size is None:
            return
        try:
            # I420/NV12 pipelines prefer even dimensions.
            W = max(16, int(win_w) & ~1)
            H = max(16, int(win_h) & ~1)
            client = (int(win_w), int(win_h))
            if self.hw_post_mode:
                # VA-API postproc with add-borders=true handles scaling and
                # letterboxing in GPU hardware when boxcaps keeps PAR 1/1.
                key = (W, H)
                if key == self.scale_key and not force:
                    self.applied_window_size = client
                    return
                self.boxcaps.set_property(
                    "caps",
                    Gst.Caps.from_string(
                        f"video/x-raw,format=BGRx,width={W},height={H},pixel-aspect-ratio=1/1"
                    ),
                )
                self.scale_key = key
                self.applied_window_size = client
                log(f"render fit (hw) -> window {W}x{H}")
                return
            cw0, ch0 = self.content_size
            if cw0 <= 0 or ch0 <= 0:
                return
            scale = min(W / cw0, H / ch0)
            cw = min(W, max(2, int(round(cw0 * scale)) & ~1))
            ch = min(H, max(2, int(round(ch0 * scale)) & ~1))
            left = (W - cw) // 2
            right = W - cw - left
            top = (H - ch) // 2
            bottom = H - ch - top
            key = (W, H, cw, ch, left, right, top, bottom)
            if key == self.scale_key and not force and self.scale_probe_id is None:
                self.applied_window_size = client
                return
            if self.scale_probe_id is not None and self.scale_pending == key:
                self.scale_pending_client = client
                return
            self.scale_pending = key
            self.scale_pending_client = client
            if self.scale_probe_id is None:
                # Block the video stream at the crop output while the caps and
                # box borders are changed together.  Without this a buffer can
                # slip between the two property updates and fail negotiation.
                pad = self.crop.get_static_pad("src")
                self.scale_probe_id = pad.add_probe(
                    Gst.PadProbeType.BLOCK_DOWNSTREAM, self.on_scale_blocked, None
                )
                self.scale_probe_pad = pad
        except Exception as exc:
            log(f"updating render size failed: {exc}")

    def on_scale_blocked(self, _pad, _info, _data=None):
        GLib.idle_add(self.apply_blocked_scale)
        return Gst.PadProbeReturn.OK

    def apply_blocked_scale(self):
        try:
            key = self.scale_pending
            if key is not None and not self.closing:
                W, H, cw, ch, left, right, top, bottom = key
                self.smartbox.set_property("left", -left)
                self.smartbox.set_property("right", -right)
                self.smartbox.set_property("top", -top)
                self.smartbox.set_property("bottom", -bottom)
                self.scalecaps.set_property(
                    "caps",
                    Gst.Caps.from_string(f"video/x-raw,format=I420,width={cw},height={ch}"),
                )
                self.boxcaps.set_property(
                    "caps",
                    Gst.Caps.from_string(f"video/x-raw,format=I420,width={W},height={H}"),
                )
                self.scale_key = key
                self.applied_window_size = self.scale_pending_client or (W, H)
                self.scale_pending = None
                log(
                    f"render fit -> window {W}x{H} content {cw}x{ch} "
                    f"(borders l={left} r={right} t={top} b={bottom})"
                )
        except Exception as exc:
            log(f"updating render size failed: {exc}")
        finally:
            self.remove_scale_probe()
        return False

    def remove_scale_probe(self):
        pad = self.scale_probe_pad
        probe_id = self.scale_probe_id
        self.scale_probe_id = None
        self.scale_probe_pad = None
        if pad is not None and probe_id is not None:
            try:
                pad.remove_probe(probe_id)
            except Exception:
                pass

    def try_fit_pending(self):
        if self.closing or not self.fit_pending:
            return
        if self.xid is None:
            self.xid = self.x11.find_video_window()
            if self.xid:
                self.x11.rename(self.xid)
        if self.xid is not None and self.fit_aspect:
            size = self.x11.fit_window(self.xid, self.fit_aspect)
            self.fit_pending = False
            self.auto_fit_done = True
            if size:
                self.applied_window_size = size
                self.window_candidate = size
                self.window_candidate_count = 0
                self.update_render_size(size[0], size[1], force=True)

    def poll_window(self):
        if self.closing:
            return False
        if self.xid is None:
            self.xid = self.x11.find_video_window()
            if self.xid:
                self.x11.rename(self.xid)
                log("video window ready")
                self.try_fit_pending()
                size = self.x11.window_size(self.xid)
                if size and self.content_size and self.scale_mode:
                    self.update_render_size(size[0], size[1], force=True)
            return True
        size = self.x11.window_size(self.xid)
        if size is None:
            # ximagesink does not always report a destroyed X window on its
            # bus; notice the window disappearing ourselves and tell the core.
            self.closing = True
            print("window was closed", file=sys.stderr, flush=True)
            self.quit_code = 42
            self.loop.quit()
            return False
        if self.scale_mode and self.content_size:
            if size == self.window_candidate:
                self.window_candidate_count += 1
            else:
                self.window_candidate = size
                self.window_candidate_count = 1
            # Wait until a manual resize settles (~400 ms) before changing
            # scaler caps, so dragging the window does not thrash playback.
            if (
                self.window_candidate_count >= 3
                and size != self.applied_window_size
                and not self.scale_idle
            ):
                self.scale_idle = True
                GLib.idle_add(self.apply_pending_scale, size)
        return True

    def apply_pending_scale(self, size):
        self.scale_idle = False
        if self.closing:
            return False
        current = self.x11.window_size(self.xid) if self.xid else None
        if current != size:
            return False
        self.update_render_size(size[0], size[1], force=False)
        return False

    def on_bus_message(self, _bus, msg):
        mtype = msg.type
        if mtype == Gst.MessageType.STATE_CHANGED:
            if not self.playing_reported and msg.src == self.pipeline:
                _old, new, _pending = msg.parse_state_changed()
                if new == Gst.State.PLAYING:
                    self.playing_reported = True
                    log("pipeline playing")
        elif mtype == Gst.MessageType.ERROR:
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
                # video window: disconnect the current cast session, but keep
                # the sink running for the next connection.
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
        self.remove_scale_probe()
        self.pipeline.set_state(Gst.State.NULL)
        return self.quit_code

    def shutdown(self):
        self.closing = True
        self.scale_pending = None
        self.remove_scale_probe()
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
