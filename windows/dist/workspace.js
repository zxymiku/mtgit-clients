import { connectTeam } from './team.js';
import { el, btn, pill, formatBytes, renderDiffDom, errText } from './renderers.js';

const $ = (id) => document.getElementById(id);
const { Channel, invoke } = window.__TAURI__.core;
const call = (action, args = {}) => invoke('collaborate', { request: { action, ...args } });
const git = (action, args = {}) => invoke('desktop_git', { request: { action, ...args } });

let repository;
let currentPage = 'projects';
let historyVersion = 0;
let activeCommit;
let onChoice;
let selectedProject;
const projectAccess = new Map();
let projectFolders = {};
try { projectFolders = JSON.parse(localStorage.getItem('mtgit-project-paths') || '{}') || {}; } catch {}
let selection = new Set();
let activeFile;
let busy = false;
let previewVersion = 0;
let viewMode = 'changes'; // 'changes' | 'existing' | 'history'
let lastChangesSignature = '';
let lastFocusRefreshAt = 0;
let existingRenderLimit = 150;
let fileFilterTimer;
let existingFilterTimer;
let swAvailable = false;
let recent = [];
try {
  recent = JSON.parse(localStorage.getItem('mtgit-recent') || '[]');
  if (!Array.isArray(recent)) recent = [];
  recent = recent.filter((p) => typeof p === 'string');
} catch { recent = []; }

function basename(path) {
  return String(path || '').split(/[\\/]/).filter(Boolean).at(-1) || path;
}

function extractProjectId(remote) {
  const m = String(remote || '').match(/\/api\/git\/(\d+)\.git$/);
  return m ? Number(m[1]) : null;
}

function showNotice(message = '', isError = false) {
  const element = $('notice');
  element.textContent = message;
  element.hidden = !message;
  element.classList.toggle('error', isError);
}

function visibleChanges() {
  const query = $('file-filter').value.trim().toLowerCase();
  return (repository?.changes || []).filter((c) => c.path.toLowerCase().includes(query));
}

function visibleExisting() {
  const query = $('existing-filter').value.trim().toLowerCase();
  const cat = $('existing-category-filter').value;
  return (repository?.existingFiles || []).filter(
    (f) => (!cat || f.category === cat) && f.path.toLowerCase().includes(query),
  );
}

function updateControls() {
  for (const node of document.querySelectorAll('#git-page button, #git-page select, #git-page input[type=checkbox], #open-repo, #show-clone')) {
    node.disabled = busy;
  }
  const changes = visibleChanges();
  const stagedCount = (repository?.changes || []).filter((c) => c.staged || /^[MADTRC]/.test(c.status)).length;
  $('stage').disabled = busy || !selection.size;
  $('unstage').disabled = busy || !(repository?.changes || []).some((c) => selection.has(c.path) && /^[MADTRC]/.test(c.status));
  $('commit-staged').hidden = !(repository?.merging || stagedCount > 0);
  $('commit-staged').disabled = busy || !(repository?.merging || stagedCount > 0);
  $('merge-branch').disabled = busy || repository?.merging || !(repository?.branches || []).some((b) => b !== repository.branch);
  $('stage-hunk').disabled = busy || !activeFile;
  $('discard-file').hidden = !activeFile;
  $('discard-file').disabled = busy || !activeFile;
  $('track-branch').disabled = busy || !(repository?.remoteBranches || []).some((b) => !(repository?.branches || []).includes(b.slice(7)));

  $('select-all').checked = changes.length > 0 && changes.every((c) => selection.has(c.path));
  $('select-all').indeterminate = changes.some((c) => selection.has(c.path)) && !$('select-all').checked;
  $('select-all').disabled = busy || !changes.length;

  const readOnly = projectAccess.get(repository?.remote) === false || projectAccess.get(extractProjectId(repository?.remote)) === false;
  $('commit').disabled = busy || !selection.size;
  $('commit-and-push').disabled = busy || !selection.size || !repository?.remote || !repository?.branch || readOnly;
  $('fetch').disabled = busy || !repository?.remote;
  $('pull').disabled = busy || !repository?.tracking;
  $('push').disabled = busy || !repository?.remote || !repository?.branch || readOnly;
  $('push').title = readOnly ? '当前项目仅可只读浏览，不能推送覆盖' : '';
  const pid = extractProjectId(repository?.remote);
  $('sync-sw-previews').hidden = !(swAvailable && pid && !readOnly);
  $('sync-sw-previews').disabled = busy || !(swAvailable && pid && !readOnly);
  $('sw-auto-preview').disabled = busy;
  $('message').readOnly = busy;
  $('selected-count').textContent = `已选 ${selection.size} / 改动 ${repository?.changes?.length || 0}`;
}

async function run(task, progress, success) {
  if (busy) return false;
  busy = true;
  updateControls();
  showNotice(progress);
  try {
    const result = await task();
    showNotice(success || (typeof result === 'string' ? result : ''));
    return true;
  } catch (error) {
    showNotice(errText(error), true);
    return false;
  } finally {
    busy = false;
    updateControls();
  }
}

function renderRecent() {
  for (const id of ['recent', 'recent-switch']) {
    const control = $(id);
    control.replaceChildren(
      new Option(id === 'recent' ? '选择历史打开的本地目录…' : '切换最近目录…', ''),
      ...recent.map((p) => new Option(`${basename(p)} — ${p}`, p)),
    );
  }
  $('recent-control').hidden = recent.length === 0;
}

function remember(path, remote) {
  recent = [path, ...recent.filter((p) => p !== path)].slice(0, 15);
  localStorage.setItem('mtgit-recent', JSON.stringify(recent));
  const pid = extractProjectId(remote);
  if (pid) {
    projectFolders[pid] = path;
    projectFolders[remote] = path;
    localStorage.setItem('mtgit-project-paths', JSON.stringify(projectFolders));
    void call('bind_repo', { project_id: pid, path }).catch(() => {});
  }
  renderRecent();
}

function statusPillClass(kind) {
  if (kind === 'added') return 'pill-ok';
  if (kind === 'deleted') return 'pill-danger';
  if (kind === 'conflicted') return 'pill-danger';
  return 'pill-warn';
}

function renderChanges() {
  const list = $('files');
  const visible = visibleChanges();
  const frag = document.createDocumentFragment();

  for (const change of visible) {
    const row = el('li');
    row.classList.toggle('active', activeFile === change.path);

    const checkbox = el('input', { type: 'checkbox', checked: selection.has(change.path) });
    checkbox.setAttribute('aria-label', `选择 ${change.path}`);
    checkbox.onchange = () => {
      if (checkbox.checked) selection.add(change.path);
      else selection.delete(change.path);
      updateControls();
    };

    const badge = pill(change.kindLabel || '已修改', statusPillClass(change.kind));
    badge.title = `状态代码 ${change.status}`;

    const fileBtn = btn(`${change.path}`, () => {
      activeFile = change.path;
      for (const sibling of list.children) sibling.classList.toggle('active', sibling === row);
      updateControls();
      void displayDiff();
    }, 'file-btn');
    fileBtn.append(
      el('div', {
        className: 'muted',
        text: `${change.category || '文件'} · ${formatBytes(change.size)}`,
      }),
    );

    row.append(checkbox, badge, fileBtn);
    frag.append(row);
  }

  if (!frag.children.length) {
    const li = el('li', 'empty');
    if (repository?.changes?.length) {
      li.textContent = '没有符合当前搜索条件的文件改动。';
    } else {
      const existingN = repository?.existingCount ?? (repository?.existingFiles?.length || 0);
      li.append(
        el(
          'div',
          'banner-box banner-ok',
          el('strong', { text: '✅ 本地目录与云端最新版本完全一致，没有待提交修改' }),
          el('span', {
            className: 'muted',
            text: `项目已有 ${existingN} 个同步文件均未发生内容变动（可切换到上方「📁 项目已有文件库」浏览）。`,
          }),
        ),
      );
    }
    frag.append(li);
  }
  list.replaceChildren(frag);
}

function renderExistingFiles() {
  if (viewMode !== 'existing') return;
  const wrap = $('existing-list');
  const items = visibleExisting();
  if (!items.length) {
    wrap.replaceChildren(el('p', { className: 'muted', style: 'padding: 16px;', text: '当前筛选下没有未改动文件。' }));
    return;
  }
  const frag = document.createDocumentFragment();
  const slice = items.slice(0, existingRenderLimit);
  for (const item of slice) {
    const metaParts = [item.category, formatBytes(item.size)];
    if (item.isLfs) metaParts.push('Git LFS 大文件同步');
    frag.append(
      el(
        'div',
        'team-row',
        el('div', '', el('strong', { text: item.path }), el('div', { className: 'muted', text: metaParts.join(' · ') })),
        pill('已同步 · 未修改', 'pill-ok'),
      ),
    );
  }
  if (items.length > slice.length) {
    frag.append(
      el(
        'div',
        'toolbar',
        btn(`显示更多（当前显示 ${slice.length} / ${items.length} 个文件）`, () => {
          existingRenderLimit += 150;
          renderExistingFiles();
        }, 'btn-sm'),
      ),
    );
  }
  wrap.replaceChildren(frag);
}

async function displayDiff() {
  const version = ++previewVersion;
  $('diff-title').textContent = activeFile ? `改动对比：${activeFile}` : '改动明细对比';
  $('diff').textContent = activeFile ? '正在读取改动对比…' : '请在左侧选择确实修改过的文件查看细节。';
  if (!activeFile) return;
  try {
    const diff = await git('diff', { path: repository.path, file: activeFile });
    if (version !== previewVersion) return;
    $('diff').replaceChildren(renderDiffDom(diff));
  } catch (error) {
    if (version === previewVersion) $('diff').textContent = errText(error);
  }
}

async function loadCommitTaskOptions(pid) {
  const select = $('commit-task-link');
  select.replaceChildren(new Option('不关联任务', ''));
  if (!pid) return;
  try {
    const { tasks } = await call('tasks', { id: pid });
    for (const t of (tasks || []).filter((x) => x.status !== 'done')) {
      select.add(new Option(`#${t.issue_index || t.id} ${t.title}`, String(t.id)));
    }
  } catch {}
}

function buildStatusSignature(next) {
  const ch = (next.changes || []).map((c) => `${c.path}:${c.status}:${c.size}`).join('|');
  const br = (next.branches || []).join(',');
  return `${next.path}||${ch}||${next.branch}||${br}||${next.ahead}:${next.behind}||${next.existingCount}`;
}

async function refresh(path = repository?.path, { silent = false, expectedRemote } = {}) {
  const next = await git('status', { path });
  if (expectedRemote && next.remote !== expectedRemote) {
    throw new Error('本地目录指向了其他项目，请选择对应的项目目录。');
  }
  const nextSig = buildStatusSignature(next);
  if (next.path !== repository?.path) {
    selection = new Set();
    activeFile = undefined;
    existingRenderLimit = 150;
    $('message').value = '';
    remember(next.path, next.remote);
    $('file-filter').value = '';
    const pid = extractProjectId(next.remote);
    void loadCommitTaskOptions(pid);
  } else if (silent && repository && nextSig === lastChangesSignature) {
    repository = next;
    return;
  }
  lastChangesSignature = nextSig;
  repository = next;
  const paths = new Set((next.changes || []).map((c) => c.path));
  selection = new Set([...selection].filter((f) => paths.has(f)));
  if (!paths.has(activeFile)) activeFile = next.changes?.[0]?.path;

  $('welcome').hidden = true;
  $('workspace').hidden = $('repo-tools').hidden = false;
  $('repo-name').textContent = basename(next.path);
  $('repo-path').textContent = next.path;

  $('changes-count').textContent = String((next.changes || []).length);
  $('existing-count').textContent = String(next.existingCount ?? (next.existingFiles || []).length);

  $('branches').replaceChildren();
  if (!next.branch || !(next.branches || []).includes(next.branch)) {
    $('branches').add(new Option(next.branch || '游离版本 (HEAD)', ''));
  }
  for (const name of next.branches || []) $('branches').add(new Option(name, name));
  $('branches').value = (next.branches || []).includes(next.branch) ? next.branch : '';

  const conflicts = (next.changes || []).filter((c) => c.kind === 'conflicted').length;
  $('tracking').textContent = conflicts
    ? `存在 ${conflicts} 处文件冲突`
    : next.merging
      ? '分支合并中'
      : next.tracking
        ? `待上传 ${next.ahead} 项 · 云端新版本 ${next.behind} 项`
        : '仅本地分支（未发布至云端）';
  $('push').textContent = next.tracking ? `⬆️ 上传已提交版本${next.ahead ? ` (${next.ahead})` : ''}` : '⬆️ 发布分支到云端';

  renderChanges();
  if (viewMode === 'existing') renderExistingFiles();
  updateControls();
  if (viewMode === 'history' && !silent) await showHistory();
  else if (viewMode === 'changes') void displayDiff();
}

async function openFolder(matchingProject) {
  await run(async () => {
    const path = await invoke('choose_git_directory');
    if (!path) return;
    await refresh(path, { expectedRemote: matchingProject?.url });
    if (matchingProject) $('invitation').hidden = true;
  }, '正在打开并校验本地工作目录…');
}

async function showHistory() {
  const commits = await git('history', { path: repository.path });
  const list = $('log');
  list.replaceChildren();
  let selected;
  for (const commit of commits) {
    const li = document.createElement('li');
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = `${commit.subject || '（无修改说明）'} · ${commit.sha.slice(0, 8)}`;
    button.append(el('div', { className: 'muted', text: [commit.author, commit.date, commit.refs].filter(Boolean).join(' · ') }));
    button.onclick = () => {
      for (const node of list.querySelectorAll('button')) node.setAttribute('aria-current', String(node === button));
      void inspectCommit(commit);
    };
    if (!selected || commit.sha === activeCommit?.sha) selected = button;
    li.append(button);
    list.append(li);
  }
  if (selected) selected.click();
  else {
    activeCommit = undefined;
    $('history-diff').textContent = '暂无提交记录。';
    $('link-task').hidden = true;
  }
}

async function inspectCommit(commit) {
  const version = ++historyVersion;
  activeCommit = commit;
  $('history-title').textContent = `版本详情 (${commit.sha.slice(0, 12)})`;
  $('link-task').hidden = !extractProjectId(repository?.remote);
  $('history-diff').textContent = '正在读取本次提交内容…';
  try {
    const diff = await git('inspect', { path: repository.path, sha: commit.sha });
    if (version === historyVersion) $('history-diff').replaceChildren(renderDiffDom(diff));
  } catch (error) {
    if (version === historyVersion) $('history-diff').textContent = errText(error);
  }
}

async function selectView(mode) {
  viewMode = mode;
  $('changes-tab').setAttribute('aria-pressed', String(mode === 'changes'));
  $('existing-tab').setAttribute('aria-pressed', String(mode === 'existing'));
  $('history-tab').setAttribute('aria-pressed', String(mode === 'history'));
  $('working-view').hidden = mode !== 'changes';
  $('existing-view').hidden = mode !== 'existing';
  $('history-view').hidden = mode !== 'history';
  if (mode === 'history') await run(showHistory, '正在加载版本历史…');
  else if (mode === 'existing') renderExistingFiles();
  else void displayDiff();
}

function showClone(project) {
  $('remote-url').readOnly = Boolean(project);
  $('remote-url').value = project?.url || '';
  $('directory-name').value = project?.directoryName || '';
  $('clone-path').value = '';
  $('clone-here').checked = false;
  $('reconcile-existing').checked = false;
  $('directory-name').disabled = false;
  $('clone-dialog').showModal();
}

async function sync(action, message, args = {}) {
  await run(async () => {
    await git(action, { path: repository.path, ...args });
    await refresh();
  }, '正在与云端同步最新数据…', message);
}

function selectPage(next) {
  currentPage = next;
  const isGit = next === 'git';
  $('team-page').hidden = isGit;
  $('git-page').hidden = !isGit;
  for (const item of document.querySelectorAll('[data-page]')) {
    item.setAttribute('aria-pressed', String(item.dataset.page === next));
  }
  team.open(next);
}

function choice(title, items, callback, details = '') {
  if (!items.length) {
    showNotice('当前没有可选择的操作项。', true);
    return;
  }
  $('choice-title').textContent = title;
  $('choice-details').hidden = !details;
  $('choice-details').textContent = details;
  $('choice-value').replaceChildren(...items.map(([value, label]) => new Option(label, value)));
  onChoice = callback;
  $('choice-dialog').showModal();
}

async function openProjectGit(project) {
  selectedProject = project;
  projectAccess.set(project.url, project.writable);
  const pid = extractProjectId(project.url);
  if (pid) projectAccess.set(pid, project.writable);
  selectPage('git');
  const candidatePath = project.boundPath || (pid && projectFolders[pid]) || projectFolders[project.url];
  if (candidatePath) {
    const loaded = await run(
      () => refresh(candidatePath, { expectedRemote: project.url }),
      '正在打开并核验本地项目目录…',
    );
    if (loaded) {
      $('invitation').hidden = true;
      return;
    }
  }
  $('invitation').hidden = false;
  $('project-name').textContent = project.writable ? `${project.name}（可提交推送）` : `${project.name}（只读模式）`;
  $('project-url').textContent = project.url;
}

function onSessionReady(sessionData) {
  swAvailable = Boolean(sessionData.swAvailable);
  $('sw-auto-preview').checked = sessionData.autoSwPreview !== false;
  $('sw-auto-wrap').title = swAvailable
    ? '已检测到本机 SolidWorks，提交零件/装配体时将自动后台生成网页三维预览'
    : '当前电脑未检测到 SolidWorks，仅提交原始工程文件（已安装 SolidWorks 的电脑或 STEP 文件可自动生成网页预览）';
  updateControls();
  if (sessionData.serverOrigin) {
    const hostLabel = sessionData.serverOrigin.replace(/^https?:\/\//, '');
    const status = sessionData.checking ? '正在校验登录会话'
      : sessionData.offline ? '离线本地模式（支持本地看图/提交，联网后一键推送）'
        : sessionData.authenticated ? '已连接实时协同服务' : '请登录或注册账号';
    $('server-status-bar').textContent = `${hostLabel} · ${status}`;
  }
  if (sessionData.repoPaths) {
    for (const [pid, p] of Object.entries(sessionData.repoPaths)) {
      projectFolders[pid] = p;
    }
    localStorage.setItem('mtgit-project-paths', JSON.stringify(projectFolders));
  }
  if (Array.isArray(sessionData.recentPaths) && sessionData.recentPaths.length) {
    const merged = [...new Set([...sessionData.recentPaths, ...recent])].slice(0, 15);
    recent = merged;
    localStorage.setItem('mtgit-recent', JSON.stringify(recent));
    renderRecent();
  }
}

const team = connectTeam({ openProjectGit, selectPage, choice, onSessionReady });
for (const tab of document.querySelectorAll('[data-page]')) tab.onclick = () => selectPage(tab.dataset.page);

$('choice-form').onsubmit = async (event) => {
  event.preventDefault();
  const value = $('choice-value').value;
  const action = onChoice;
  $('choice-dialog').close();
  await run(async () => action(value), '正在执行…');
};

$('open-repo').onclick = () => { selectPage('git'); void openFolder(); };
$('welcome-open').onclick = () => { void openFolder(); };
$('show-clone').onclick = () => { selectPage('git'); showClone(selectedProject); };
$('welcome-clone').onclick = () => { showClone(selectedProject); };
$('clone-project').onclick = () => showClone(selectedProject);
$('open-project-folder').onclick = () => openFolder(selectedProject);
$('dismiss-project').onclick = () => { $('invitation').hidden = true; };
$('remote-url').oninput = (event) => {
  try { $('directory-name').value = basename(new URL(event.target.value).pathname).replace(/\.git$/, ''); }
  catch { $('directory-name').value = ''; }
};
$('choose-path').onclick = async () => {
  try {
    const path = await invoke('choose_git_directory');
    if (path) $('clone-path').value = path;
  } catch (error) { showNotice(errText(error), true); }
};
$('clone-here').onchange = (event) => { $('directory-name').disabled = event.target.checked; };
$('clone-form').onsubmit = async (event) => {
  event.preventDefault();
  if (!$('clone-path').value) { $('choose-path').focus(); return; }
  const remote = $('remote-url').value.trim();
  const parent = $('clone-path').value;
  const directory_name = $('clone-here').checked ? null : $('directory-name').value.trim();
  const reconcile_existing = $('reconcile-existing').checked;
  $('clone-dialog').close();
  await run(async () => {
    const result = await git('clone', { remote, parent, directory_name, reconcile_existing });
    await refresh(result.path);
    if (remote === selectedProject?.url) $('invitation').hidden = true;
  }, '正在拉取仓库并核验文件内容指纹，请稍候…', reconcile_existing ? '已智能关联本地已有目录，真实差异已单独列出。' : '项目仓库已克隆到本地，无任何误报待提交修改。');
};

for (const id of ['recent', 'recent-switch']) {
  $(id).onchange = (event) => {
    if (event.target.value) void run(() => refresh(event.target.value), '正在打开并校验本地仓库…');
  };
}
for (const button of document.querySelectorAll('[data-close]')) {
  button.onclick = () => $(button.dataset.close).close();
}

$('select-all').onchange = (event) => {
  for (const c of visibleChanges()) {
    if (event.target.checked) selection.add(c.path);
    else selection.delete(c.path);
  }
  renderChanges();
  updateControls();
};

function buildCommitMessage() {
  const raw = $('message').value.trim();
  const taskOpt = $('commit-task-link').selectedOptions[0];
  if (taskOpt && taskOpt.value) {
    const tagMatch = taskOpt.textContent.match(/^#\d+/);
    if (tagMatch && !raw.includes(tagMatch[0])) {
      return `${raw} (关联任务 ${tagMatch[0]})`;
    }
  }
  return raw;
}

async function performCommit(alsoPush = false) {
  if (!selection.size) return;
  const msg = buildCommitMessage();
  if (!msg) {
    showNotice('请填写简短的中文修改说明（例如：调整外壳散热孔尺寸）。', true);
    $('message').focus();
    return;
  }
  let extraSwNote = '';
  const ok = await run(async () => {
    const out = await git('commit', { path: repository.path, files: [...selection], message: msg });
    if (typeof out === 'string' && out.includes('🧊')) {
      extraSwNote = ' · 已自动附带 SolidWorks 三维网页预览几何';
    }
    if (alsoPush) {
      await git('push', { path: repository.path, publish: !repository.tracking });
    }
    $('message').value = '';
    selection.clear();
    await refresh();
  }, alsoPush ? '正在保存版本（若含 SolidWorks 模型将自动导出三维预览）并推送至云端…' : '正在创建本地版本提交…');
  if (ok) {
    showNotice(
      alsoPush
        ? `已提交修改并成功推送到 MTGit 云端${extraSwNote}！`
        : `已保存到本地版本记录${extraSwNote}，点击右上方「上传已提交版本」即可同步给团队。`,
    );
  }
}

$('commit-form').onsubmit = async (event) => {
  event.preventDefault();
  const staged = event.submitter?.id === 'commit-staged';
  if (staged) {
    await run(async () => {
      await git('commit_staged', { path: repository.path, message: buildCommitMessage() });
      $('message').value = '';
      await refresh();
    }, '正在提交暂存区…', '暂存区已提交成功。');
    return;
  }
  await performCommit(false);
};
$('commit-and-push').onclick = () => void performCommit(true);

$('discard-file').onclick = async () => {
  if (!activeFile) return;
  const target = activeFile;
  if (!window.confirm(`确定要放弃文件「${target}」在本地的全部未提交修改吗？此操作无法撤销。`)) return;
  await run(async () => {
    await git('discard_paths', { path: repository.path, files: [target], confirmed: true });
    selection.delete(target);
    await refresh();
  }, '正在恢复文件…', `已放弃「${target}」的本地修改。`);
};

$('identity').onclick = () => $('identity-dialog').showModal();
$('identity-form').onsubmit = async (event) => {
  event.preventDefault();
  const name = $('author-name').value;
  const email = $('author-email').value;
  $('identity-dialog').close();
  await run(() => git('identity', { path: repository.path, name, email }), '', '仓库署名设置已保存。');
};
$('branches').onchange = (event) => {
  const branch = event.target.value;
  void run(async () => {
    try { await git('switch_branch', { path: repository.path, branch, create: false }); }
    finally { await refresh(); }
  }, '正在切换分支…');
};
$('new-branch').onclick = () => $('branch-dialog').showModal();
$('branch-form').onsubmit = async (event) => {
  event.preventDefault();
  const branch = $('branch-name').value.trim();
  $('branch-dialog').close();
  await run(async () => {
    await git('switch_branch', { path: repository.path, branch, create: true });
    $('branch-name').value = '';
    await refresh();
  }, '正在创建并切换分支…', '已切换到新分支。');
};

$('changes-tab').onclick = () => selectView('changes');
$('existing-tab').onclick = () => selectView('existing');
$('history-tab').onclick = () => selectView('history');
$('folder').onclick = () => run(() => git('open_folder', { path: repository.path }));
$('refresh').onclick = () => run(() => refresh(), '正在核验工作区文件指纹…', '已完成工作区文件核验。');
$('fetch').onclick = () => sync('fetch', '已检查云端最新更新状态。');
$('pull').onclick = () => sync('pull', '已拉取云端最新图纸与文件。');
$('push').onclick = () => sync('push', '已将本地提交上传至 MTGit 云端！', { publish: !repository.tracking });

$('file-filter').oninput = () => {
  clearTimeout(fileFilterTimer);
  fileFilterTimer = setTimeout(() => { renderChanges(); updateControls(); }, 120);
};
$('existing-filter').oninput = () => {
  clearTimeout(existingFilterTimer);
  existingFilterTimer = setTimeout(() => { existingRenderLimit = 150; renderExistingFiles(); }, 120);
};
$('existing-category-filter').onchange = () => { existingRenderLimit = 150; renderExistingFiles(); };
$('sw-auto-preview').onchange = () => {
  void call('set_auto_sw_preview', { enabled: $('sw-auto-preview').checked }).catch(() => {});
};
async function generateAssemblyPreview(pid, target = null) {
  const onProgress = new Channel();
  onProgress.onmessage = (message) => showNotice(message);
  const res = await invoke('sync_sw_previews', {
    projectId: pid,
    target,
    onProgress,
  });
  if (!target && res?.assemblyChoices?.length) {
    choice('选择要生成三维预览的总装配体', res.assemblyChoices.map(path => [path, path]),
      (filePath) => generateAssemblyPreview(pid, { filePath, commitSha: res.commitSha }));
  }
  return res?.message || '三维预览补全处理完成。';
}

$('sync-sw-previews').onclick = () => {
  const pid = extractProjectId(repository?.remote);
  if (!pid) return;
  void run(() => generateAssemblyPreview(pid), '正在读取项目总装配体…');
};

for (const [id, unstage] of [['stage', false], ['unstage', true]]) {
  $(id).onclick = () => run(async () => {
    const files = (repository.changes || [])
      .filter((c) => selection.has(c.path) && (!unstage || /^[MADTRC]/.test(c.status)))
      .map((c) => c.path);
    await git('stage', { path: repository.path, files, unstage });
    await refresh();
  }, unstage ? '正在取消暂存…' : '正在暂存文件…');
}
$('track-branch').onclick = () => {
  const branches = (repository.remoteBranches || []).filter((b) => !(repository.branches || []).includes(b.slice(7)));
  choice('检出远程分支', branches.map((b) => [b, b]), async (branch) => {
    await git('track_branch', { path: repository.path, branch });
    await refresh();
    return '已检出远程分支。';
  });
};
$('merge-branch').onclick = () => {
  const branches = (repository.branches || []).filter((b) => b !== repository.branch);
  choice(`合并到 ${repository.branch}`, branches.map((b) => [b, b]), async (branch) => {
    try { return await git('merge', { path: repository.path, branch }); }
    finally { await refresh(); }
  });
};
$('stage-hunk').onclick = async () => {
  const file = activeFile;
  try {
    const hunks = await git('hunks', { path: repository.path, file });
    choice('选择需要暂存的文本差异块', hunks.map((hunk, i) => [String(i), hunk.split('\n')[0]]), async (value) => {
      await git('stage_hunk', { path: repository.path, file, hunk: hunks[Number(value)] });
      await refresh();
      return '已暂存所选差异块。';
    }, hunks.join('\n'));
  } catch (error) { showNotice(errText(error), true); }
};
$('stash').onclick = async () => {
  try {
    const details = await git('stash', { path: repository.path, operation: 'list' });
    const items = [['save', '临时储藏当前改动（保留工作区干净）']];
    if (details) items.push(['apply_latest', '恢复最近一次储藏的改动']);
    choice('临时储藏改动', items, async (operation) => {
      try { await git('stash', { path: repository.path, operation }); }
      finally { await refresh(); }
      return '储藏操作已完成。';
    }, details);
  } catch (error) { showNotice(errText(error), true); }
};
$('link-task').onclick = async () => {
  try { await team.linkCommit(repository.remote, activeCommit.sha); }
  catch (error) { showNotice(errText(error), true); }
};

const updateButtonLabel = $('apply-update-btn').textContent;
const checkUpdateLabel = $('check-update-btn').textContent;
const updateStages = {
  checking: '正在检查更新清单…',
  downloading: '正在下载增量包…',
  resuming: '下载连接中断，正在重连…',
  verifying: '正在校验下载文件…',
  extracting: '正在解压并校验新程序…',
  installing: '正在写入并安装更新…',
  waitingForApproval: '请在 Windows 授权弹窗中允许安装更新。',
  restarting: '安装完成，正在重启客户端…',
};
let checkingUpdate = false;
let applyingUpdate = false;
let lastUpdateInfo = null;

function showUpdateNotice(message, isError = false) {
  if (currentPage === 'git') {
    showNotice(message, isError);
  } else {
    const box = $('team-status');
    box.textContent = message;
    box.hidden = false;
    box.classList.toggle('is-error', isError);
  }
}

async function checkUpdates(manual = false) {
  if (checkingUpdate || applyingUpdate) return;
  if (!manual && (document.hidden || busy || document.querySelector('dialog[open]'))) return;
  checkingUpdate = true;
  const checkButton = $('check-update-btn');
  checkButton.disabled = true;
  checkButton.textContent = '正在检查…';
  try {
    const info = await invoke('check_app_update');
    if (applyingUpdate) return;
    if (info?.hasUpdate) {
      lastUpdateInfo = info;
      const sizeValue = info.otaAvailable ? info.gzSize : info.installerSize;
      const sizeLabel = info.otaAvailable ? '增量包' : '安装包';
      const sizeText = sizeValue > 0 ? ` · ${sizeLabel} ${formatBytes(sizeValue)}` : '';
      $('update-title').textContent = `🚀 发现新版本 v${info.latestVersion}（当前 v${info.currentVersion}${sizeText}）`;
      $('update-notes').textContent = info.notesZh || (
        info.otaAvailable
          ? '安装更新后会自动重启客户端。'
          : '该版本的签名增量包暂未就绪，可点击右侧按钮直接下载最新安装包。'
      );
      $('apply-update-btn').hidden = !info.otaAvailable;
      $('apply-update-btn').textContent = updateButtonLabel;
      const dlBtn = $('open-update-download-btn');
      const hasDownloadTarget = Boolean(info.installerUrl || info.downloadsUrl);
      dlBtn.hidden = !hasDownloadTarget;
      dlBtn.classList.toggle('accent', !info.otaAvailable);
      dlBtn.textContent = !info.otaAvailable && info.installerUrl ? '⬇️ 下载新版安装包' : '🌐 前往下载页';
      $('update-progress').hidden = true;
      $('update-banner').hidden = false;
    } else {
      lastUpdateInfo = null;
      $('update-banner').hidden = true;
      if (manual) showUpdateNotice(`✅ 当前 Windows 工作台 v${info.currentVersion} 已是最新版本。`);
    }
  } catch (error) {
    if (manual && !applyingUpdate) showUpdateNotice(errText(error), true);
  } finally {
    checkingUpdate = false;
    checkButton.disabled = applyingUpdate;
    checkButton.textContent = checkUpdateLabel;
  }
}

function showUpdateProgress({ stage, received, total, bytesPerSecond }) {
  const status = $('update-status');
  const bar = $('update-bar');
  const bytes = $('update-bytes');
  const label = updateStages[stage];
  if (status.textContent !== label) status.textContent = label;
  status.classList.remove('is-error');
  $('update-progress').hidden = false;
  bar.hidden = false;
  if (stage === 'downloading' || stage === 'resuming') {
    bar.max = total;
    bar.value = received;
    const percent = Math.floor(received / total * 100);
    const speed = bytesPerSecond > 0 ? ` · ${formatBytes(bytesPerSecond)}/s` : '';
    bytes.textContent = `${formatBytes(received)} / ${formatBytes(total)} · ${percent}%${speed}`;
  } else {
    bar.removeAttribute('value');
    bytes.textContent = '';
  }
}

$('check-update-btn').onclick = () => void checkUpdates(true);
$('dismiss-update-btn').onclick = () => { $('update-banner').hidden = true; };
$('open-update-download-btn').onclick = async () => {
  const targetUrl = !lastUpdateInfo?.otaAvailable
    ? (lastUpdateInfo?.installerUrl || lastUpdateInfo?.downloadsUrl)
    : (lastUpdateInfo?.downloadsUrl || lastUpdateInfo?.installerUrl);
  if (!targetUrl) return;
  try {
    await call('open_external_url', { url: targetUrl });
  } catch (error) {
    showUpdateNotice(errText(error), true);
  }
};
$('apply-update-btn').onclick = async () => {
  if (applyingUpdate) return;
  applyingUpdate = true;
  const apply = $('apply-update-btn');
  const check = $('check-update-btn');
  const dismiss = $('dismiss-update-btn');
  const openDl = $('open-update-download-btn');
  apply.disabled = check.disabled = dismiss.disabled = openDl.disabled = true;
  apply.textContent = '更新中…';
  showUpdateProgress({ stage: 'checking' });
  let restarting = false;
  let receivingProgress = true;
  try {
    const onProgress = new Channel();
    onProgress.onmessage = (event) => {
      if (receivingProgress) showUpdateProgress(event);
    };
    const result = await invoke('apply_app_update', { onProgress });
    restarting = result.restarting === true;
    if (restarting) showUpdateProgress({ stage: result.updated ? 'restarting' : 'installing' });
    $('update-status').textContent = result.message;
    if (!restarting) {
      $('update-bar').hidden = true;
      $('update-bytes').textContent = '';
      apply.hidden = true;
    }
  } catch (error) {
    $('update-status').textContent = `更新失败。${errText(error)}`;
    $('update-status').classList.add('is-error');
    $('update-bytes').textContent = '';
    $('update-bar').hidden = true;
    apply.textContent = '重试更新';
  } finally {
    receivingProgress = false;
    if (!restarting) {
      applyingUpdate = false;
      apply.disabled = dismiss.disabled = openDl.disabled = false;
      check.disabled = checkingUpdate;
    }
  }
};

function forwardUiError(title, error) {
  const detail = error?.stack || error?.message || String(error || '');
  void invoke('append_client_dev_log', { level: 'ERROR', category: 'ui', title, detail }).catch(() => {});
}
window.addEventListener('error', (event) => {
  forwardUiError(`前端异常：${event.message || 'script error'}`, `${event.filename || ''}:${event.lineno || 0}`);
});
window.addEventListener('unhandledrejection', (event) => forwardUiError('前端未捕获异步异常', event.reason));

let devTools;
async function openDevTools() {
  try {
    const module = await import('./dev-tools.js');
    devTools ||= module.setupDevTools();
    devTools();
  } catch (error) {
    showUpdateNotice(errText(error), true);
  }
}
$('dev-mode-btn').onclick = () => void openDevTools();
window.addEventListener('keydown', (event) => {
  if (event.ctrlKey && event.shiftKey && event.key.toLowerCase() === 'd') {
    event.preventDefault();
    const dialog = $('dev-dialog');
    if (dialog.open) dialog.close();
    else void openDevTools();
  }
});
void invoke('get_dev_mode_state').then((state) => {
  if (!state?.enabled) return;
  $('dev-mode-btn').classList.add('dev-on');
  $('dev-mode-btn').textContent = '🛠️ 开发者模式 · 开启';
}).catch(() => {});

renderRecent();
setTimeout(() => void checkUpdates(false), 30_000);
setInterval(() => void checkUpdates(false), 1_800_000);
window.addEventListener('focus', () => {
  const now = Date.now();
  if (
    currentPage === 'git' &&
    repository &&
    !busy &&
    !document.querySelector('dialog[open]') &&
    now - lastFocusRefreshAt > 15_000
  ) {
    lastFocusRefreshAt = now;
    void refresh(repository.path, { silent: true }).catch(() => {});
  }
});
