const chinese = new URLSearchParams(location.search).get('lang') === 'zh-CN';
const offlineRecordings = window.vitabDemoRecordings;
const cueUpdates = [];

if (chinese) {
  document.documentElement.lang = 'zh-CN';
  document.title = 'ViTab 终端操作演示';
  document.querySelectorAll('[data-en]').forEach(element => { element.hidden = true; });
  document.querySelectorAll('[data-zh]').forEach(element => { element.hidden = false; });
  document.querySelector('.languages [lang="en"]').removeAttribute('aria-current');
  document.querySelector('.languages [lang="zh-CN"]').setAttribute('aria-current', 'page');
}

function readChapters(recording) {
  const [, ...events] = recording.trimEnd().split('\n');
  const chapters = [];
  let time = 0;
  for (const event of events) {
    const [delay, kind, value] = JSON.parse(event);
    time += delay;
    if (kind === 'm') {
      const [english, translation] = value.split('\t');
      chapters.push([time, chinese && translation ? translation : english]);
    }
  }
  return chapters;
}

function loadPlayer(terminal, inlineRecording) {
  const status = document.createElement('p');
  status.className = 'player-status';
  status.setAttribute('role', 'status');
  terminal.before(status);

  async function load() {
    status.textContent = chinese ? '正在加载录制…' : 'Loading recording…';
    try {
      if (!window.AsciinemaPlayer) {
        throw new Error(chinese ? '播放器未加载' : 'player unavailable');
      }
      let recording = inlineRecording;
      if (recording === undefined) {
        const response = await fetch(terminal.dataset.cast, { cache: 'no-cache' });
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        recording = await response.text();
      }
      const header = recording.split('\n', 1)[0];
      if (!header.startsWith('{') || JSON.parse(header).version !== 3) {
        throw new Error(chinese ? '录制格式错误' : 'invalid recording format');
      }
      const chapters = readChapters(recording);
      const player = AsciinemaPlayer.create({ data: recording }, terminal, {
        cols: 90,
        rows: 24,
        poster: 'npt:0.45',
        controls: true,
        speed: 0.6,
        markers: chapters,
        fit: 'width',
        terminalFontFamily: '"DejaVu Sans Mono", "Liberation Mono", Consolas, Menlo, monospace',
      });
      if (chapters.length) {
        const caption = terminal.parentElement.querySelector('[data-cue]');
        const update = () => {
          const time = player.getCurrentTime() ?? 0;
          const [, label] = chapters.findLast(([start]) => start <= time) ?? chapters[0];
          if (caption.textContent !== label) caption.textContent = label;
        };
        update();
        caption.hidden = false;
        cueUpdates.push(update);
      }
      status.remove();
    } catch (error) {
      status.textContent = chinese
        ? `无法加载录制文件（${error.message}）。`
        : `Could not load the recording (${error.message}).`;
      const retry = document.createElement('button');
      retry.type = 'button';
      retry.textContent = chinese ? '重试' : 'Retry';
      retry.addEventListener('click', () => window.AsciinemaPlayer ? load() : location.reload(), { once: true });
      status.append(retry);
    }
  }

  load();
}

if (location.protocol === 'file:' && !offlineRecordings) {
  const offlinePage = new URL('ViTab-demos.html', location.href);
  offlinePage.search = location.search;
  offlinePage.hash = location.hash;
  location.replace(offlinePage);
} else {
  if (offlineRecordings) {
    document.querySelector('[data-offline-link]').remove();
    for (const link of document.querySelectorAll('a.download')) {
      const filename = link.getAttribute('href');
      const blob = new Blob([offlineRecordings[filename]], { type: 'application/octet-stream' });
      link.href = URL.createObjectURL(blob);
      link.download = filename;
    }
  }
  for (const terminal of document.querySelectorAll('[data-cast]')) {
    loadPlayer(terminal, offlineRecordings?.[terminal.dataset.cast]);
  }
  setInterval(() => cueUpdates.forEach(update => update()), 200);
}
