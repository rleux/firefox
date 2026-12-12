/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#include "X11WindowVisibility.h"

#include <X11/Xlib-xcb.h>
#include <xcb/xcb.h>

#include "mozilla/UniquePtrExtensions.h"

namespace mozilla::wr {

X11WindowVisibility::~X11WindowVisibility() { Disconnect(); }

void X11WindowVisibility::Disconnect() {
  if (mObserver) {
    xcb_disconnect(mObserver);
    mObserver = nullptr;
  }
  mVisible = false;
}

bool X11WindowVisibility::WatchAncestors() {
  // A separate connection owns only our subscriptions and events.
  mObserver = xcb_connect(DisplayString(static_cast<Display*>(mDisplay)), nullptr);
  if (!mObserver || xcb_connection_has_error(mObserver)) {
    return false;
  }
  auto window = static_cast<xcb_window_t>(mWindow);
  uint32_t mask = XCB_EVENT_MASK_STRUCTURE_NOTIFY | XCB_EVENT_MASK_PROPERTY_CHANGE;
  // Bound setup work even if another client keeps reparenting the window.
  for (unsigned depth = 0; depth < 32; ++depth) {
    auto watch = xcb_change_window_attributes_checked(mObserver, window,
                                                      XCB_CW_EVENT_MASK, &mask);
    auto tree = xcb_query_tree(mObserver, window);
    UniqueFreePtr<xcb_query_tree_reply_t> reply(
        xcb_query_tree_reply(mObserver, tree, nullptr));
    UniqueFreePtr<xcb_generic_error_t> error(xcb_request_check(mObserver, watch));
    if (!reply || error) {
      return false;
    }
    if (reply->parent == reply->root || window == reply->root) {
      return true;
    }
    window = reply->parent;
    mask = XCB_EVENT_MASK_STRUCTURE_NOTIFY;
  }
  return false;
}

X11WindowVisibility::State X11WindowVisibility::Query() {
  if (!mDisplay || !mWindow || mWindow > UINT32_MAX) {
    return State::Unknown;
  }
  if (mObserver) {
    // Fall back to synchronous queries if the observer cannot keep up.
    unsigned drained = 0;
    while (auto* raw = xcb_poll_for_event(mObserver)) {
      UniqueFreePtr<xcb_generic_event_t> event(raw);
      if (++drained > 128) {
        Disconnect();
        mWatchFailed = true;
        break;
      }
      const auto type = event->response_type & 0x7f;
      if (type == XCB_REPARENT_NOTIFY || type == XCB_DESTROY_NOTIFY || !type) {
        Disconnect();
        break;
      }
      if (type == XCB_MAP_NOTIFY || type == XCB_UNMAP_NOTIFY ||
          (type == XCB_PROPERTY_NOTIFY &&
           reinterpret_cast<xcb_property_notify_event_t*>(raw)->atom == mStateAtom)) {
        mVisible = false;
      }
    }
    if (mObserver && xcb_connection_has_error(mObserver)) {
      Disconnect();
      mWatchFailed = true;
    }
    if (mVisible) {
      return State::Visible;
    }
  }
  if (!mObserver && !mWatchFailed && !WatchAncestors()) {
    Disconnect();
    mWatchFailed = true;
  }
  const auto state = QueryServer();
  // Never suppress a restore on a stale Hidden or Unknown result.
  mVisible = mObserver && state == State::Visible;
  return state;
}

X11WindowVisibility::State X11WindowVisibility::QueryServer() {
  auto* display = static_cast<Display*>(mDisplay);
  auto* connection = XGetXCBConnection(display);
  if (!connection || xcb_connection_has_error(connection)) {
    return State::Unknown;
  }
  XFlush(display);
  if (xcb_connection_has_error(connection)) {
    return State::Unknown;
  }
  if (!mStateAtom || !mHiddenAtom) {
    constexpr char stateName[] = "_NET_WM_STATE";
    constexpr char hiddenName[] = "_NET_WM_STATE_HIDDEN";
    auto stateCookie =
        xcb_intern_atom(connection, false, sizeof(stateName) - 1, stateName);
    auto hiddenCookie =
        xcb_intern_atom(connection, false, sizeof(hiddenName) - 1, hiddenName);
    xcb_generic_error_t* stateError = nullptr;
    xcb_generic_error_t* hiddenError = nullptr;
    UniqueFreePtr<xcb_intern_atom_reply_t> stateReply(
        xcb_intern_atom_reply(connection, stateCookie, &stateError));
    UniqueFreePtr<xcb_generic_error_t> freeStateError(stateError);
    UniqueFreePtr<xcb_intern_atom_reply_t> hiddenReply(
        xcb_intern_atom_reply(connection, hiddenCookie, &hiddenError));
    UniqueFreePtr<xcb_generic_error_t> freeHiddenError(hiddenError);
    if (!stateReply || !hiddenReply || stateError || hiddenError) {
      return State::Unknown;
    }
    mStateAtom = stateReply->atom;
    mHiddenAtom = hiddenReply->atom;
    if (!mStateAtom || !mHiddenAtom) {
      return State::Unknown;
    }
  }

  const auto window = static_cast<xcb_window_t>(mWindow);
  auto attributesCookie = xcb_get_window_attributes(connection, window);
  auto propertyCookie = xcb_get_property(connection, false, window, mStateAtom,
                                         XCB_ATOM_ATOM, 0, 64);
  xcb_generic_error_t* attributesError = nullptr;
  xcb_generic_error_t* propertyError = nullptr;
  UniqueFreePtr<xcb_get_window_attributes_reply_t> attributes(
      xcb_get_window_attributes_reply(connection, attributesCookie,
                                      &attributesError));
  UniqueFreePtr<xcb_generic_error_t> freeAttributesError(attributesError);
  UniqueFreePtr<xcb_get_property_reply_t> property(
      xcb_get_property_reply(connection, propertyCookie, &propertyError));
  UniqueFreePtr<xcb_generic_error_t> freePropertyError(propertyError);
  if (!attributes || !property || attributesError || propertyError ||
      xcb_connection_has_error(connection)) {
    return State::Unknown;
  }
  if (attributes->map_state == XCB_MAP_STATE_UNMAPPED ||
      attributes->map_state == XCB_MAP_STATE_UNVIEWABLE) {
    return State::Hidden;
  }
  if (attributes->map_state != XCB_MAP_STATE_VIEWABLE) {
    return State::Unknown;
  }
  if (property->type == XCB_ATOM_NONE) {
    return State::Visible;
  }
  if (property->type != XCB_ATOM_ATOM || property->format != 32 ||
      property->value_len > 64 ||
      xcb_get_property_value_length(property.get()) !=
          static_cast<int>(property->value_len * sizeof(xcb_atom_t))) {
    return State::Unknown;
  }
  auto* states =
      static_cast<const xcb_atom_t*>(xcb_get_property_value(property.get()));
  for (uint32_t i = 0; i < property->value_len; ++i) {
    if (states[i] == mHiddenAtom) {
      return State::Hidden;
    }
  }
  return property->bytes_after ? State::Unknown : State::Visible;
}

}  // namespace mozilla::wr
