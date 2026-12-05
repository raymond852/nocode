// @ts-check
// 任务通知提示音（原版 taskNotificationSound）。
import { prefs } from "./store.js";

/** @type {HTMLAudioElement|null} */
let audio = null;

export async function playNotificationSound() {
  // 通知和声音是两个开关，最终判定收在播放入口，调用方不用各判一次
  const { notifications, notificationSound } = prefs.peek();
  if (!notifications || !notificationSound) return;
  if (!audio) {
    audio = new Audio("/assets/task-notification-pop.mp3");
    audio.preload = "auto";
  }
  try {
    // 同一实例反复用时不回到起点，下一次经常直接静默
    audio.pause();
    audio.currentTime = 0;
    await audio.play();
  } catch {
    // 音效失败不影响通知本身
  }
}
