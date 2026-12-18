/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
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
struct WrXRender {
  Display* display;
  Window window;
  Picture destination;
  XRenderPictFormat* argb;
  XSyncFence fence;
  ImportPixmap import;
  void* library;
};
}
#else
struct WrXRender {};
#endif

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

extern "C" void wr_xr_close(WrXRender* a) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
  if (getenv("WR_XRENDER_LOG")) {
    fprintf(stderr, "WR XR close window=%#lx\n", a->window);
  }
  XSyncDestroyFence(a->display, a->fence);
  if (a->destination) {
    XRenderFreePicture(a->display, a->destination);
  }
  dlclose(a->library);
  delete a;
#endif
}

extern "C" uint64_t wr_xr_import(WrXRender* a, int fd, uint32_t size,
                                  uint16_t w, uint16_t h, uint16_t pitch) {
#if defined(MOZ_WIDGET_GTK) && defined(MOZ_X11)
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
  attrs.repeat = RepeatNormal;
  auto picture = XRenderCreatePicture(a->display, pixmap, a->argb,
                                      CPRepeat, &attrs);
  XFreePixmap(a->display, pixmap);
  return picture;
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
extern "C" void wr_xr_draw(WrXRender* a, const WrXRenderOp* ops, size_t count) {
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
  XFlush(a->display);
#endif
}
