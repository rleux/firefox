/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#include "VulkanImageRetirement.h"

#include "RenderCompositorVulkan.h"
#include "RenderThread.h"

namespace mozilla::wr {
void VulkanImageRetirement::Add(VulkanImageRelease&& aRelease,
                                Callback&& aNotify, bool aFrameDriven) {
  MOZ_ASSERT(RenderThread::IsInRenderThread());
  mShuttingDown |= RenderThread::Get()->HasShutdown();
  mPending.push_back({std::move(aRelease), std::move(aNotify)});
  mSharedPolls = 0;
  Arm(aFrameDriven ? kIdleReleaseMs : kReleaseDelayMs);
}

void VulkanImageRetirement::ConsumeCompleted() {
  MOZ_ASSERT(RenderThread::IsInRenderThread());
  // Keep the existing deadline across frames. Stop() would orphan the
  // delayed task and force another wakeup to schedule its replacement.
  while (!mPending.empty() && mPending.front().mRelease.IsComplete()) {
    auto entry = std::move(mPending.front());
    mPending.pop_front();
    entry.mNotify(entry.mRelease.GetValue(), WrVulkanReleaseStatus::Complete);
  }
}

void VulkanImageRetirement::Defer(std::function<void()>&& aCallback) {
  MOZ_ASSERT(RenderThread::IsInRenderThread());
  mShuttingDown |= RenderThread::Get()->HasShutdown();
  mCallbacks.push_back(std::move(aCallback));
  RetrySoon();
}
void VulkanImageRetirement::RetrySoon() {
  mSharedPolls = 0;
  Arm(2);
}
void VulkanImageRetirement::Arm(uint32_t aDelayMs) {
  if (mShuttingDown || (mTimer.IsRunning() && mPollDelayMs <= aDelayMs) ||
      RenderThread::Get()->HasShutdown()) {
    return;
  }
  mTimer.Stop();
  mPollDelayMs = aDelayMs;
  mTimer.Start(base::TimeDelta::FromMilliseconds(aDelayMs), this,
               &VulkanImageRetirement::Poll);
}
bool VulkanImageRetirement::TrySharePoll(RenderCompositorVulkan* aCompositor) {
  MOZ_ASSERT(RenderThread::IsInRenderThread());
  if (!mTimer.IsRunning() || mPending.empty() || mPollDelayMs > kIdleReleaseMs) {
    return false;
  }
  mFramePolls.insertBack(aCompositor);
  return true;
}

void VulkanImageRetirement::Schedule() {
  MOZ_ASSERT(RenderThread::IsInRenderThread());
  uint64_t workId = 0;
  const bool retiring = wr_vulkan_native_retirement_pending(&workId);
  if (retiring || workId != mWorkId) {
    mWorkId = workId;
    mSharedPolls = 0;
  } else if (mTimer.IsRunning()) {
    return;
  }
  if (mPending.empty() || !mCallbacks.empty()) {
    RetrySoon();
  } else if (!mTimer.IsRunning()) {
    Arm(kReleaseDelayMs);
  }
}
void VulkanImageRetirement::Poll() {
  MOZ_ASSERT(RenderThread::IsInRenderThread());
  bool nativeProgress = false;
  const bool nativePending =
      wr_vulkan_process_native_work(nullptr, &nativeProgress);
  // Native retirement has just driven device callbacks. Consume their
  // published completion before invoking potentially reentrant release code.
  while (auto* compositor = mFramePolls.popFirst()) {
    compositor->CheckPendingFrames(/* aPollDevice */ false);
  }
  size_t remaining = mPending.size();
  while (remaining--) {
    auto entry = std::move(mPending.front());
    mPending.pop_front();
    auto status = entry.mRelease.GetStatus();
    if (status == WrVulkanReleaseStatus::Pending) {
      mPending.push_back(std::move(entry));
    } else {
      entry.mNotify(entry.mRelease.GetValue(), status);
    }
  }
  remaining = mCallbacks.size();
  while (remaining--) {
    auto callback = std::move(mCallbacks.front());
    mCallbacks.pop_front();
    callback();
  }
  if (nativeProgress && !mShuttingDown) {
    RenderThread::Get()->WakePendingNativeImages();
  }
  if (!nativePending && mPending.empty() && mCallbacks.empty()) {
    mTimer.Stop();
    mSharedPolls = 0;
    return;
  }
  uint64_t workId = 0;
  const bool retiring = wr_vulkan_native_retirement_pending(&workId);
  if (nativeProgress || retiring || !mPending.empty() || !mCallbacks.empty() ||
      workId != mWorkId) {
    mSharedPolls = 0;
  } else if (mSharedPolls < 30) {
    ++mSharedPolls;
  }
  mWorkId = workId;
  Arm(mSharedPolls < 16 ? 2 : mSharedPolls < 30 ? 16 : 100);
}
void VulkanImageRetirement::BeginShutdown() {
  MOZ_ASSERT(RenderThread::IsInRenderThread());
  mShuttingDown = true;
  mFramePolls.clear();
  mTimer.Stop();
}
void VulkanImageRetirement::FinishShutdown() {
  MOZ_ASSERT(RenderThread::IsInRenderThread());
  BeginShutdown();
  wr_vulkan_process_native_work(nullptr, nullptr);
  wr_vulkan_shutdown_native_work();
  while (!mPending.empty()) {
    auto entry = std::move(mPending.front());
    mPending.pop_front();
    auto status = entry.mRelease.GetStatus();
    if (status == WrVulkanReleaseStatus::Pending) {
      status = WrVulkanReleaseStatus::Abandoned;
    }
    entry.mNotify(entry.mRelease.GetValue(), status);
  }
  while (!mCallbacks.empty()) {
    auto callback = std::move(mCallbacks.front());
    mCallbacks.pop_front();
    callback();
  }
}
}  // namespace mozilla::wr
