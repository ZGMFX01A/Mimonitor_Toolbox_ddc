'use strict';

const get = (id) => document.getElementById(id);

const themeToggle = get('theme-toggle');
const shotPickers = document.querySelectorAll('[data-shot-picker]');
const shotViews = document.querySelectorAll('[data-shot-view]');

function showShot(appearance) {
  for (const picker of shotPickers) {
    for (const button of picker.querySelectorAll('[data-shot]')) {
      button.setAttribute('aria-pressed', button.dataset.shot === appearance);
    }
  }
  for (const view of shotViews) view.hidden = view.dataset.shotView !== appearance;
}

function showTheme(appearance) {
  document.documentElement.dataset.theme = appearance;
  themeToggle.setAttribute('aria-pressed', appearance === 'light');
  showShot(appearance);
}

showTheme(document.documentElement.dataset.theme === 'light' ? 'light' : 'dark');
themeToggle.addEventListener('click', () => {
  const next = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
  showTheme(next);
  try {
    localStorage.setItem('mimonitor-site-theme', next);
  } catch {
    // The theme still works when browser storage is disabled.
  }
});

for (const picker of shotPickers) {
  for (const button of picker.querySelectorAll('[data-shot]')) {
    button.addEventListener('click', () => showShot(button.dataset.shot));
  }
}

for (const tabList of document.querySelectorAll('[data-tabs]')) {
  const tabs = [...tabList.querySelectorAll('[role="tab"]')];
  const status = get('workbench-status-text');

  function activate(active, moveFocus) {
    for (const tab of tabs) {
      const selected = tab === active;
      tab.setAttribute('aria-selected', selected);
      tab.tabIndex = selected ? 0 : -1;
      get(tab.getAttribute('aria-controls')).hidden = !selected;
    }
    if (tabList.classList.contains('stage-tabs')) {
      status.textContent = active.id === 'demo-tab' ? '网页模拟 · 不连接设备' : '来自仓库的真实界面';
    }
    if (moveFocus) active.focus();
  }

  for (const tab of tabs) {
    tab.addEventListener('click', () => activate(tab, false));
  }
  tabList.addEventListener('keydown', (event) => {
    const current = tabs.indexOf(event.target);
    if (current < 0) return;
    const vertical = tabList.getAttribute('aria-orientation') === 'vertical';
    let next;
    switch (event.key) {
      case vertical ? 'ArrowDown' : 'ArrowRight':
        next = (current + 1) % tabs.length;
        break;
      case vertical ? 'ArrowUp' : 'ArrowLeft':
        next = (current + tabs.length - 1) % tabs.length;
        break;
      case 'Home':
        next = 0;
        break;
      case 'End':
        next = tabs.length - 1;
        break;
      default:
        return;
    }
    event.preventDefault();
    activate(tabs[next], true);
  });
}

const compactLayout = matchMedia('(max-width: 680px)');
const compatTabs = get('ddc-tab').parentElement;
function setTabOrientation() {
  compatTabs.setAttribute('aria-orientation', compactLayout.matches ? 'horizontal' : 'vertical');
}
setTabOrientation();
compactLayout.addEventListener('change', setTabOrientation);

const mainRange = get('main-range');
const sideRange = get('side-range');
const mainDisplay = get('main-display');
const sideDisplay = get('side-display');
const mainMonitor = get('main-monitor');
const sceneStatus = get('scene-status');
const sceneButtons = [...document.querySelectorAll('[data-scene]')];
const lightButtons = [...document.querySelectorAll('[data-light]')];
const osdButtons = [...document.querySelectorAll('[data-osd]')];

const scenes = {
  day: { main: 72, side: 54, tone: [0, -16], sat: 1, light: 'warm', restore: '18:00' },
  night: { main: 28, side: 16, tone: [22, 10], sat: .78, light: 'warm', restore: '01:00' },
  game: { main: 91, side: 62, tone: [-78, -110], sat: .9, light: 'cool', restore: '23:30' },
};

function paintBrightness(range, display, output) {
  const value = range.valueAsNumber;
  range.style.setProperty('--fill', value + '%');
  display.style.setProperty('--screen-brightness', .12 + value * .0104);
  output.value = value + '%';
}

function paintScreens() {
  paintBrightness(mainRange, mainDisplay, get('main-value'));
  paintBrightness(sideRange, sideDisplay, get('side-value'));
}

for (const range of [mainRange, sideRange]) {
  range.addEventListener('input', paintScreens);
}

function selectLight(button) {
  for (const option of lightButtons) option.setAttribute('aria-pressed', option === button);
  mainMonitor.style.setProperty('--lamp-color', button.style.getPropertyValue('--swatch'));
  get('light-value').textContent = button.getAttribute('aria-label');
}

function setOsd(button, visible) {
  button.setAttribute('aria-pressed', visible);
  get('osd-' + button.dataset.osd).hidden = !visible;
}

function applyScene(button) {
  const scene = scenes[button.dataset.scene];
  for (const option of sceneButtons) option.setAttribute('aria-pressed', option === button);
  mainRange.value = scene.main;
  sideRange.value = scene.side;
  [mainDisplay, sideDisplay].forEach((display, index) => {
    display.style.setProperty('--screen-tone', scene.tone[index] + 'deg');
    display.style.setProperty('--screen-saturation', scene.sat);
  });
  paintScreens();
  selectLight(lightButtons.find((light) => light.dataset.light === scene.light));
  for (const osd of osdButtons) setOsd(osd, button.dataset.scene === 'game' && osd.dataset.osd === 'refresh');
  sceneStatus.textContent = scene.restore + ' 恢复原画面 · 演示';
}

for (const button of sceneButtons) button.addEventListener('click', () => applyScene(button));
for (const button of lightButtons) button.addEventListener('click', () => selectLight(button));
for (const button of osdButtons) {
  button.addEventListener('click', () => setOsd(button, button.getAttribute('aria-pressed') !== 'true'));
}
applyScene(sceneButtons[0]);

const timeRange = get('time-range');
timeRange.addEventListener('input', () => {
  const hour = timeRange.valueAsNumber;
  const clock = String(hour).padStart(2, '0') + ':00';
  get('time-value').value = clock;
  timeRange.setAttribute('aria-valuetext', clock);
  get('time-status').textContent = hour >= 22 || hour < 1
    ? '已应用夜间预设 · 01:00 恢复'
    : (hour === 1 ? '任务结束 · 已还原原画面' : '原画面 · 22:00 应用夜间预设');
});

const processToggle = get('process-toggle');
processToggle.addEventListener('click', () => {
  const closed = processToggle.getAttribute('aria-pressed') !== 'true';
  processToggle.setAttribute('aria-pressed', closed);
  get('processes').toggleAttribute('data-closed', closed);
  get('ui-state').textContent = closed ? '已结束 · 绘图资源释放' : '运行中 · 窗口与绘图';
  processToggle.textContent = closed ? '模拟打开主界面' : '模拟关闭到托盘';
});

const lightbox = get('lightbox');
const lightboxImage = get('lightbox-image');
for (const link of document.querySelectorAll('[data-zoom]')) {
  link.addEventListener('click', (event) => {
    if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    lightboxImage.src = link.href;
    lightboxImage.alt = link.querySelector('img').alt;
    lightbox.showModal();
  });
}
lightbox.addEventListener('click', (event) => {
  if (event.target !== lightbox) return;
  const { left, right, top, bottom } = lightbox.getBoundingClientRect();
  if (event.clientX < left || event.clientX > right || event.clientY < top || event.clientY > bottom) lightbox.close();
});

if (matchMedia('(hover: hover) and (pointer: fine)').matches) {
  for (const tile of document.querySelectorAll('[data-spotlight]')) {
    let frame = 0;
    tile.addEventListener('pointermove', (event) => {
      if (frame) return;
      const { clientX, clientY } = event;
      frame = requestAnimationFrame(() => {
        const bounds = tile.getBoundingClientRect();
        tile.style.setProperty('--mx', clientX - bounds.left + 'px');
        tile.style.setProperty('--my', clientY - bounds.top + 'px');
        frame = 0;
      });
    }, { passive: true });
  }
}

async function resolveDownload() {
  const download = get('download');
  const repo = download.href.slice(0, -'/releases'.length);
  const endpoint = 'https://api.github.com/repos/ZGMFX01A/Mimonitor_Toolbox_ddc/releases/latest';
  try {
    const response = await fetch(endpoint, { signal: AbortSignal.timeout(5000) });
    if (!response.ok) return;
    const release = await response.json();
    const asset = release.assets?.find(({ name }) => name === 'MimonitorToolbox.exe');
    if (!asset?.browser_download_url?.startsWith(repo + '/releases/download/')) return;
    download.href = asset.browser_download_url;
    const version = get('release-tag');
    if (release.tag_name) {
      version.textContent = release.tag_name;
      version.hidden = false;
    }
  } catch {
    // The default link always leads to Releases, including without JavaScript.
  }
}

resolveDownload();
