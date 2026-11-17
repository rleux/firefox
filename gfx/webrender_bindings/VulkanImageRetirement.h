/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#ifndef MOZILLA_WR_VULKAN_IMAGE_RETIREMENT_H
#define MOZILLA_WR_VULKAN_IMAGE_RETIREMENT_H

#include <deque>
#include <functional>

#include "RenderTextureHost.h"
#include "base/timer.h"
#include "mozilla/LinkedList.h"

namespace mozilla::wr {
class RenderCompositorVulkan;

class VulkanImageRetirement final {
 public:
  static constexpr uint32_t kReleaseDelayMs = 12;
  using Callback = std::function<void(uint64_t, WrVulkanReleaseStatus)>;
  void Add(VulkanImageRelease&&, Callback&&, bool aFrameDriven = false);
  void ConsumeCompleted();
  void Defer(std::function<void()>&&);
  bool TrySharePoll(RenderCompositorVulkan* aCompositor);
  void Schedule();
  void RetrySoon();
  void Poll();
  void BeginShutdown();
  void FinishShutdown();

 private:
  // Bound the last return when animation stops or the window disappears.
  static constexpr uint32_t kIdleReleaseMs = 48;
  void Arm(uint32_t aDelayMs);
  struct Entry {
    VulkanImageRelease mRelease;
    Callback mNotify;
  };
  std::deque<Entry> mPending;
  std::deque<std::function<void()>> mCallbacks;
  // Non-owning. Each compositor can join a pending poll only once.
  LinkedList<RenderCompositorVulkan> mFramePolls;
  base::OneShotTimer<VulkanImageRetirement> mTimer;
  bool mShuttingDown = false;
  uint32_t mSharedPolls = 0;
  uint32_t mPollDelayMs = 2;
  uint64_t mWorkId = 0;
};
}  // namespace mozilla::wr
#endif
