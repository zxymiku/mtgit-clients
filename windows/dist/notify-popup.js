const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);

let currentItem = null;
let autoHideTimer = null;
let hovered = false;

function scheduleAutoHide(priority) {
  if (autoHideTimer) clearTimeout(autoHideTimer);
  const delay = priority >= 4 ? 26000 : 14000;
  autoHideTimer = setTimeout(() => {
    if (!hovered && currentItem) {
      void invoke('dismiss_notification_popup', { id: currentItem.id, all: false }).catch(() => {});
    }
  }, delay);
}

async function renderPopup() {
  try {
    const items = await invoke('get_pending_popup_notifications');
    if (!Array.isArray(items) || !items.length) {
      await invoke('dismiss_notification_popup', { all: true }).catch(() => {});
      return;
    }
    const item = items[0];
    currentItem = item;
    const shell = $('shell');
    shell.classList.toggle('prio-urgent', item.priority >= 5);
    shell.classList.toggle('prio-high', item.priority === 4);

    $('badge').textContent =
      item.priority >= 5 ? '🚨 紧急升级催促' : item.priority === 4 ? '⚡ 重要催促提醒' : '🔔 协同通知';
    $('queue-count').textContent = items.length > 1 ? `1 / ${items.length} 条未读` : '';
    $('notif-title').textContent = item.title || 'MTGit 协同提醒';
    $('notif-body').textContent = item.body || '';
    $('notif-time').textContent = item.createdAt || '刚刚';

    scheduleAutoHide(item.priority || 3);
  } catch {}
}

window.__reloadPopup = () => void renderPopup();

$('shell').addEventListener('mouseenter', () => {
  hovered = true;
  if (autoHideTimer) clearTimeout(autoHideTimer);
});

$('shell').addEventListener('mouseleave', () => {
  hovered = false;
  if (currentItem) scheduleAutoHide(currentItem.priority || 3);
});

$('open-btn').onclick = async () => {
  if (!currentItem) return;
  await invoke('open_notification_target', {
    id: currentItem.id,
    linkUrl: currentItem.linkUrl || '/',
  }).catch(() => {});
};

$('dismiss-btn').onclick = async () => {
  await invoke('dismiss_notification_popup', {
    id: currentItem?.id || null,
    all: false,
  }).catch(() => {});
};

$('close-all').onclick = async () => {
  await invoke('dismiss_notification_popup', {
    id: null,
    all: true,
  }).catch(() => {});
};

window.addEventListener('DOMContentLoaded', () => void renderPopup());
void renderPopup();
