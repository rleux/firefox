/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
#  include "RenderLinuxTextureHost.h"
#  include "mozilla/widget/DMABufSurface.h"
#  include "mozilla/ScopeExit.h"
#  include <poll.h>
#  include <sys/stat.h>
#  pragma GCC visibility push(default)
#  include <X11/Xlib-xcb.h>
#  include <X11/extensions/Xrender.h>
#  include <X11/extensions/sync.h>
#  pragma GCC visibility pop
#  include <dlfcn.h>
#  include <unistd.h>

namespace {
using ImportPixmap = xcb_void_cookie_t (*)(xcb_connection_t*, uint32_t,
                                           uint32_t, uint32_t, uint16_t,
                                           uint16_t, uint16_t, uint8_t,
                                           uint8_t, int32_t);
// Retain a small producer swapchain. The duplicate pins its dma-buf inode
// independently of FD reuse and publication lifetime.
struct CanvasPicture {
  mozilla::UniqueFileHandle file;
  dev_t dev;
  ino_t inode;
  uint32_t width, height, pitch;
  int32_t dstWidth, dstHeight;
  bool opaque, flip;
  Picture picture;
  unsigned age = 0;
};

struct CanvasRead {
  RefPtr<mozilla::wr::RenderTextureHost> host;
  DMABufSurface* surface;
  int fd;
  Picture transient;
};

struct WrXRender {
  Display* display;
  Window window;
  Picture destination;
  XRenderPictFormat* argb;
  XSyncFence fence;
  ImportPixmap import;
  void* library;
  // With the last frame still leased, two active WebGL canvases rotate
  // through five buffers each. Keep both sets without reimporting on wrap.
  static constexpr size_t kMaxCanvasPictures = 10;
  AutoTArray<CanvasPicture, kMaxCanvasPictures> pictures{};
  AutoTArray<CanvasRead, 4> readers{};
  bool drained = false;

  // One published batch per window. Before publication readers holds the
  // provisional locks instead. Only the RenderThread accesses either state.
  xcb_get_input_focus_cookie_t completion{};
  WrXRender* next = nullptr;
  base::OneShotTimer<WrXRender> idle = base::OneShotTimer<WrXRender>();
  mozilla::TimeStamp dispatched;
  bool pending = false;
  bool failed = false;

  bool Retire();
  void RetireIdle();
};

static WrXRender* pendingWindows = nullptr;

bool WrXRender::Retire() {
  if (!pending) {
    return !failed;
  }
  WrXRender** link = &pendingWindows;
  while (*link != this) {
    link = &(*link)->next;
  }
  *link = next;
  next = nullptr;
  auto* reply = xcb_get_input_focus_reply(XGetXCBConnection(display),
                                          completion, nullptr);
  pending = false;
  drained = reply != nullptr && !failed;
  free(reply);
  for (auto& reader : readers) {
    pollfd pfd{reader.fd, POLLOUT, 0};
    int result = -1;
    if (drained) {
      do {
        result = poll(&pfd, 1, 2000);
      } while (result < 0 && errno == EINTR);
    }
    const bool retired = result == 1 && pfd.revents == POLLOUT;
    failed |= !retired;
    if (reader.surface) {
      reader.surface->UnlockForeignRGB(!retired);
    } else {
      XRenderFreePicture(display, reader.transient);
    }
  }
  readers.Clear();
  return !failed;
}

void WrXRender::RetireIdle() {
  if (!pending) {
    return;
  }
  // An older timer may fire during a newer frame. Don't wait on a new
  // publication here. The next frame normally retires it before this timer.
  if ((mozilla::TimeStamp::Now() - dispatched).ToMilliseconds() < 16) {
    idle.Start(base::TimeDelta::FromMilliseconds(32), this, &WrXRender::RetireIdle);
    return;
  }
  Retire();
}
}
#else
struct WrXRender {};
#endif

#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
static bool RetireXRenderPublication(mozilla::wr::RenderTextureHost* aHost) {
  if (!pendingWindows) {
    return true;
  }
  const auto id = aHost->VulkanPublicationId();
  if (!id) {
    return true;
  }
  for (auto* a = pendingWindows; a;) {
    auto* next = a->next;
    for (auto& reader : a->readers) {
      if (!reader.surface && reader.host->VulkanPublicationId() == id) {
        if (!a->Retire()) {
          return false;
        }
        break;
      }
    }
    a = next;
  }
  return true;
}
#endif

extern "C" bool wr_xr_begin(WrXRender* a) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  return a->Retire();
#else
  return false;
#endif
}

extern "C" WrXRender* wr_xr_open(void* aDisplay, uint64_t aWindow) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  auto* d = static_cast<Display*>(aDisplay);
  int major, minor;
  XWindowAttributes attr{};
  if (!XGetWindowAttributes(d, aWindow, &attr) ||
      !XRenderQueryVersion(d, &major, &minor) ||
      !XSyncInitialize(d, &major, &minor) || major < 3 ||
      (major == 3 && minor < 1)) {
    return nullptr;
  }
  auto* format = XRenderFindVisualFormat(d, attr.visual);
  auto* argb = XRenderFindStandardFormat(d, PictStandardARGB32);
  if (!format || !argb) {
    return nullptr;
  }
  void* lib = dlopen("libxcb-dri3.so.0", RTLD_LOCAL | RTLD_NOW);
  if (!lib) {
    return nullptr;
  }
  auto import = reinterpret_cast<ImportPixmap>(
      dlsym(lib, "xcb_dri3_pixmap_from_buffer_checked"));
  if (!import) {
    dlclose(lib);
    return nullptr;
  }
  return new WrXRender{d, static_cast<Window>(aWindow),
                       XRenderCreatePicture(d, aWindow, format, 0, nullptr),
                       argb, XSyncCreateFence(d, aWindow, 0), import, lib};
#else
  return nullptr;
#endif
}

extern "C" bool wr_xr_window(WrXRender* a, void* display, uint64_t window) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  if (!a->Retire()) {
    return false;
  }
  if (a->destination) {
    XRenderFreePicture(a->display, a->destination);
    a->destination = 0;
    a->window = 0;
  }
  if (!window) {
    return true;
  }
  XWindowAttributes attr{};
  if (a->display != display || !XGetWindowAttributes(a->display, window, &attr)) {
    return false;
  }
  auto* format = XRenderFindVisualFormat(a->display, attr.visual);
  if (!format) {
    return false;
  }
  a->window = static_cast<Window>(window);
  a->destination = XRenderCreatePicture(a->display, a->window, format, 0, nullptr);
  return true;
#else
  return false;
#endif
}

extern "C" void wr_xr_cancel(WrXRender* a) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  for (auto& reader : a->readers) {
    if (reader.surface) {
      reader.surface->UnlockForeignRGB();
    } else {
      XRenderFreePicture(a->display, reader.transient);
    }
  }
  a->readers.Clear();
  // Age zero pins pictures for the current plan. A rejected mixed frame
  // must not pin its WebGL pictures through subsequent fallback frames.
  for (auto& entry : a->pictures) {
    if (!entry.age) {
      entry.age = 1;
    }
  }
#endif
}

extern "C" void wr_xr_close(WrXRender* a) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  if (getenv("WR_XRENDER_LOG")) {
    fprintf(stderr, "WR XR close window=%#lx\n", a->window);
  }
  a->idle.Stop();
  a->Retire();
  wr_xr_cancel(a);
  for (const auto& entry : a->pictures) {
    XRenderFreePicture(a->display, entry.picture);
  }
  XSyncDestroyFence(a->display, a->fence);
  if (a->destination) {
    XRenderFreePicture(a->display, a->destination);
  }
  dlclose(a->library);
  delete a;
#endif
}

#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
static Picture ImportPicture(WrXRender* a, int fd, uint32_t size, uint16_t w,
                             uint16_t h, uint16_t pitch, bool opaque,
                             int repeat) {
  auto* format = a->argb;
  if (opaque) {
    // Opaque canvases need constant alpha even if the producer wrote zero.
    XRenderPictFormat rgb{};
    rgb.type = PictTypeDirect;
    rgb.depth = 32;
    rgb.direct.red = 16;
    rgb.direct.green = 8;
    rgb.direct.redMask = rgb.direct.greenMask = rgb.direct.blueMask = 255;
    format = XRenderFindFormat(a->display, PictFormatType | PictFormatDepth |
        PictFormatRed | PictFormatGreen | PictFormatBlue | PictFormatRedMask |
        PictFormatGreenMask | PictFormatBlueMask | PictFormatAlphaMask, &rgb, 0);
    if (!format) {
      return 0;
    }
  }
  auto* c = XGetXCBConnection(a->display);
  int handle = dup(fd);
  if (handle < 0) {
    return 0;
  }
  uint32_t pixmap = xcb_generate_id(c);
  auto cookie = a->import(c, pixmap, a->window, size, w, h, pitch, 32, 32,
                          handle);
  if (auto* error = xcb_request_check(c, cookie)) {
    free(error);
    return 0;
  }
  XRenderPictureAttributes attrs{};
  attrs.repeat = repeat;
  auto picture = XRenderCreatePicture(a->display, pixmap, format, CPRepeat, &attrs);
  XFreePixmap(a->display, pixmap);
  return picture;
}

static Picture CanvasSource(WrXRender* a, int fd, uint32_t w, uint32_t h,
                            uint32_t pitch, int32_t dw, int32_t dh,
                            bool opaque, bool flip, bool reusable) {
  struct stat st;
  if (!w || !h || w > INT16_MAX || h > INT16_MAX || pitch > UINT16_MAX ||
      pitch < w * 4 || pitch % 4 || dw <= 0 || dh <= 0 ||
      dw > INT16_MAX || dh > INT16_MAX || fstat(fd, &st) ||
      st.st_size < int64_t(pitch) * h || st.st_size > UINT32_MAX) {
    return 0;
  }
  if (reusable) {
    for (auto& entry : a->pictures) {
      if (entry.inode == st.st_ino && entry.dev == st.st_dev &&
          entry.width == w && entry.height == h && entry.pitch == pitch &&
          entry.dstWidth == dw && entry.dstHeight == dh &&
          entry.opaque == opaque && entry.flip == flip) {
        entry.age = 0;
        return entry.picture;
      }
    }
  }
  if (reusable && a->pictures.Length() == WrXRender::kMaxCanvasPictures) {
    auto* oldest = std::max_element(a->pictures.Elements(),
        a->pictures.Elements() + a->pictures.Length(),
        [](const auto& x, const auto& y) { return x.age < y.age; });
    if (!oldest->age) {
      return 0;
    }
    XRenderFreePicture(a->display, oldest->picture);
    a->pictures.RemoveElementAt(oldest - a->pictures.Elements());
  }
  mozilla::UniqueFileHandle pin;
  if (reusable) {
    pin.reset(dup(fd));
    if (!pin) {
      return 0;
    }
  }
  Picture pic = ImportPicture(a, fd, st.st_size, w, h, pitch, opaque, RepeatPad);
  if (!pic) {
    return 0;
  }
  if (flip || w != uint32_t(dw) || h != uint32_t(dh)) {
    XTransform transform{};
    transform.matrix[0][0] = XDoubleToFixed(double(w) / dw);
    transform.matrix[1][1] = XDoubleToFixed((flip ? -double(h) : double(h)) / dh);
    transform.matrix[1][2] = flip ? XDoubleToFixed(h) : 0;
    transform.matrix[2][2] = XDoubleToFixed(1);
    XRenderSetPictureTransform(a->display, pic, &transform);
    if (w != uint32_t(dw) || h != uint32_t(dh)) {
      XRenderSetPictureFilter(a->display, pic, FilterBilinear, nullptr, 0);
    }
  }
  if (reusable) {
    a->pictures.AppendElement(CanvasPicture{std::move(pin), st.st_dev, st.st_ino,
        w, h, pitch, dw, dh, opaque, flip, pic});
  }
  return pic;
}
#endif

extern "C" uint64_t wr_xr_canvas(WrXRender* a, uint64_t id, uint8_t channel,
                                  int32_t dw, int32_t dh, bool flip,
                                  bool (*ready)(int)) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  using namespace mozilla::wr;
  auto* host = RenderThread::Get()->GetRenderTexture(ExternalImageId{id});
  if (!host || channel > 1) {
    return 0;
  }
  auto* linuxHost = host->AsRenderLinuxTextureHost();
  if (!linuxHost) {
    // WebGPU exports a new immutable allocation per publication. Avoid
    // pinning a cache full of these one-shot images after X has read them.
    const auto* image = host->XRenderCanvas();
    if (!image) {
      return 0;
    }
    Picture pic = CanvasSource(a, image->fd, image->width, image->height,
                               image->stride, dw, dh, channel == 1, flip, false);
    if (pic) {
      a->readers.AppendElement(CanvasRead{host, nullptr, image->fd, pic});
    }
    return pic;
  }
  auto* surface = linuxHost->GetSurface()->GetAsDMABufSurface();
  auto* desc = surface ? surface->GetForeignRGBDescriptor() : nullptr;
  // Only the validated, linear ARGB8888 WebGL publication is eligible.
  if (!desc || desc->fourccFormat() != 0x34325241 || desc->offsets()[0] ||
      !surface->TryLockForeignRGB()) {
    return 0;
  }
  auto rollback = mozilla::MakeScopeExit([&] { surface->UnlockForeignRGB(); });
  if (!ready(desc->fence()[0]->GetHandle())) {
    return 0;
  }
  auto pic = CanvasSource(a, desc->fds()[0]->GetHandle(), desc->width()[0],
                          desc->height()[0], desc->strides()[0], dw, dh,
                          channel == 1, flip, true);
  if (pic) {
    a->readers.AppendElement(CanvasRead{host, surface, desc->fds()[0]->GetHandle(), 0});
    rollback.release();
  }
  return pic;
#else
  return 0;
#endif
}

extern "C" uint64_t wr_xr_import(WrXRender* a, int fd, uint32_t size,
                                  uint16_t w, uint16_t h, uint16_t pitch) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  return ImportPicture(a, fd, size, w, h, pitch, false, RepeatNormal);
#else
  return 0;
#endif
}

extern "C" void wr_xr_free(WrXRender* a, uint64_t picture) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  XRenderFreePicture(a->display, picture);
#endif
}

extern "C" bool wr_xr_drain(WrXRender* a) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  if (!a->Retire()) {
    return false;
  }
  if (a->drained) {
    return true;
  }
  auto* d = a->display;
  if (!XSyncTriggerFence(d, a->fence) || !XSyncAwaitFence(d, &a->fence, 1)) {
    return false;
  }
  XSync(d, 0);
  return XSyncResetFence(d, a->fence);
#else
  return false;
#endif
}

struct WrXRenderOp {
  uint64_t picture;
  int32_t sx, sy, x, y, w, h;
  uint16_t color[4];
  uint32_t over;
};
extern "C" bool wr_xr_draw(WrXRender* a, const WrXRenderOp* ops, size_t count) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  for (size_t i = 0; i < count; ++i) {
    const auto& op = ops[i];
    int mode = op.over ? PictOpOver : PictOpSrc;
    if (op.picture) {
      XRenderComposite(a->display, mode, op.picture, 0, a->destination, op.sx,
                       op.sy, 0, 0, op.x, op.y, op.w, op.h);
    } else {
      XRenderColor color{op.color[0], op.color[1], op.color[2], op.color[3]};
      XRenderFillRectangle(a->display, mode, a->destination, &color, op.x,
                           op.y, op.w, op.h);
    }
  }
  a->drained = false;
  a->pictures.RemoveElementsBy([&](auto& entry) {
    if (++entry.age <= 8) {
      return false;
    }
    XRenderFreePicture(a->display, entry.picture);
    return true;
  });
  if (a->readers.IsEmpty()) {
    XFlush(a->display);
    return true;
  }
  // The reply orders the server-side fence before the reservation checks.
  // Never unlock a producer on XFlush alone. Issue the round trip now and
  // collect it at the next frame, on explicit reuse, or after idle.
  auto* d = a->display;
  a->failed = !XSyncTriggerFence(d, a->fence) ||
              !XSyncAwaitFence(d, &a->fence, 1) ||
              !XSyncResetFence(d, a->fence);
  XFlush(d);
  auto* c = XGetXCBConnection(d);
  a->completion = xcb_get_input_focus(c);
  a->failed |= xcb_flush(c) <= 0;
  a->pending = true;
  a->next = pendingWindows;
  pendingWindows = a;
  a->dispatched = mozilla::TimeStamp::Now();
  if (!a->idle.IsRunning()) {
    a->idle.Start(base::TimeDelta::FromMilliseconds(32), a,
                  &WrXRender::RetireIdle);
  }
  return !a->failed;
#else
  return false;
#endif
}
