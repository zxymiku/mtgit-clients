import {
  el,
  btn,
  pill,
  roleBadge,
  TASK_STATE_LABELS,
  TASK_PRIORITY_LABELS,
  formatBytes,
  formatDate,
  errText,
  renderMarkdownDom,
  renderDiffDom,
  renderCodeDom,
  renderSpreadsheetDom,
  sanitizeDocxDom,
  fetchAuthBlobUrl,
} from './renderers.js';

const $ = (id) => document.getElementById(id);
const { Channel, invoke } = window.__TAURI__.core;
const call = (action, args = {}) => invoke('collaborate', { request: { action, ...args } });

export function connectTeam({ openProjectGit, selectPage, choice, onSessionReady }) {
  let user;
  let page = 'projects';
  let projectId;
  let view = 'tasks'; // 'tasks' | 'files' | 'progress' | 'ai' | 'settings'
  let dirPath = '';
  let generation = 0;
  let subGeneration = 0;
  let qrPollTimer = null;
  let qrScanUrl = '';
  let swAvailable = false;
  const reads = new Map();
  let accountKey = '';
  let accountGeneration = 0;
  let activeSubViewState = null;
  let adminModule;
  let notificationRefresh;
  let renderedKey;
  let creatingProject = false;
  let createProjectRequestId = '';
  const activeDownloads = new Set();

  function openCreateProjectDialog() {
    if (creatingProject) return;
    $('cp-error').textContent = '';
    createProjectRequestId = typeof crypto?.randomUUID === 'function'
      ? crypto.randomUUID()
      : `desk_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 10)}`;
    $('create-project-dialog').showModal();
  }

  async function saveToDisk(urlPath, suggestedName, showStatus = feedback) {
    if (activeDownloads.has(urlPath)) return;
    activeDownloads.add(urlPath);
    try {
      const onProgress = new Channel();
      onProgress.onmessage = (message) => showStatus(message);
      const saved = await invoke('download_project_file', { urlPath, suggestedName, onProgress });
      showStatus(saved ? `文件已保存到：${saved}` : '已取消下载');
    } catch (error) {
      showStatus(errText(error), true);
    } finally {
      activeDownloads.delete(urlPath);
    }
  }

  const CACHEABLE_READS = new Set([
    'projects', 'project', 'my_invitations', 'files', 'tasks', 'my_tasks',
    'progress', 'progress_status', 'public_ai_shares', 'project_ai_shares', 'notifications',
    'user_directory', 'project_join_requests', 'project_setting_logs',
  ]);

  const READ_ONLY_ACTIONS = new Set([
    'session', 'projects', 'project', 'my_invitations', 'git_project',
    'files', 'file_preview', 'download_check', 'project_commits', 'commit_diff',
    'tasks', 'my_tasks', 'task', 'notifications', 'progress', 'progress_status',
    'urge_logs', 'annotations', 'public_ai_shares', 'project_ai_shares', 'ai_share_detail',
    'user_directory', 'project_join_requests', 'project_setting_logs',
    'admin_projects', 'admin_users', 'admin_invite_codes', 'admin_join_requests',
    'admin_ai_shares', 'admin_setting_logs', 'set_auto_sw_preview',
    'recommend_task_assignee', 'api_tokens', 'agent_docs',
  ]);

  function invalidateTeamCache() {
    reads.clear();
  }

  function readKey(action, args) {
    return `${action}:${JSON.stringify(args)}`;
  }

  function read(action, args) {
    const key = readKey(action, args);
    const cached = reads.get(key);
    if (cached && (cached.pending || Date.now() - cached.updated < 30_000)) return cached.promise;
    const entry = { pending: true, updated: 0 };
    entry.promise = call(action, args).then((data) => {
      entry.pending = false;
      entry.updated = Date.now();
      return data;
    }, (error) => {
      if (reads.get(key) === entry) reads.delete(key);
      throw error;
    });
    reads.delete(key);
    reads.set(key, entry);
    if (reads.size > 32) reads.delete(reads.keys().next().value);
    return entry.promise;
  }

  function feedback(text = '', isError = false) {
    const box = $('team-status');
    box.textContent = text;
    box.hidden = !text;
    box.classList.toggle('is-error', isError);
  }

  function promptNoteModal(titleText, defaultText = '') {
    return new Promise((resolve) => {
      const dialog = $('note-dialog');
      const form = $('note-dialog-form');
      const input = $('note-dialog-input');
      const cancel = $('note-dialog-cancel');
      $('note-dialog-title').textContent = titleText;
      input.value = defaultText;

      let settled = false;
      const done = (val) => {
        if (settled) return;
        settled = true;
        form.onsubmit = null;
        cancel.onclick = null;
        dialog.removeEventListener('cancel', onCancel);
        if (dialog.open) dialog.close();
        resolve(val);
      };
      const onCancel = (e) => {
        e.preventDefault();
        done(null);
      };
      form.onsubmit = (e) => {
        e.preventDefault();
        done(input.value.trim());
      };
      cancel.onclick = () => done(null);
      dialog.addEventListener('cancel', onCancel);
      dialog.showModal();
      input.focus();
    });
  }

  function setAccount(next) {
    const key = next ? `${next.id}:${next.role}:${Boolean(next.must_change_password)}` : '';
    if (key !== accountKey) {
      accountKey = key;
      accountGeneration++;
      invalidateTeamCache();
      adminModule = undefined;
      activeSubViewState = null;
      clearTimeout(notificationRefresh);
      $('unread').textContent = '';
    }
    user = next || undefined;
    const pillEl = $('user-role-pill');
    if (user) {
      const label = { empty: '空账号', member: '项目成员', leader: '项目组长', admin: '系统管理员' }[user.role] || user.role;
      pillEl.textContent = `${user.name} · ${label}`;
      pillEl.hidden = false;
      $('account-button').textContent = '退出账号';
      $('account-button').classList.remove('accent');
      $('new-project-btn').hidden = Boolean(user.must_change_password);
    } else {
      pillEl.hidden = true;
      $('account-button').textContent = '登录 / 注册';
      $('account-button').classList.add('accent');
      $('new-project-btn').hidden = true;
      $('unread').textContent = '';
    }
    $('admin-nav').hidden = user?.role !== 'admin';
  }

  async function act(action, args = {}, quiet = false) {
    const version = generation;
    const account = accountGeneration;
    try {
      const res = await (CACHEABLE_READS.has(action) ? read(action, args) : call(action, args));
      if (!READ_ONLY_ACTIONS.has(action) && account === accountGeneration) {
        if (action === 'mark_notification_read' || action === 'read_notifications') {
          reads.delete(readKey('notifications', {}));
        } else {
          invalidateTeamCache();
        }
      }
      return res;
    } catch (error) {
      if (error.status === 401 && account === accountGeneration) {
        setAccount(undefined);
        void render();
      } else if (!quiet && version === generation && account === accountGeneration) {
        feedback(errText(error), true);
      }
      throw error;
    }
  }

  // ===== Auth Dialog (Login / Invite Register / QR Scan) =====
  function switchAuthTab(tabName) {
    for (const b of document.querySelectorAll('[data-auth-tab]')) {
      b.setAttribute('aria-pressed', String(b.dataset.authTab === tabName));
    }
    $('login-form').hidden = tabName !== 'login';
    $('register-form').hidden = tabName !== 'register';
    $('qr-panel').hidden = tabName !== 'qr';
    if (tabName === 'qr') void startQrSession();
    else stopQrPoll();
  }

  function stopQrPoll() {
    if (qrPollTimer) {
      clearInterval(qrPollTimer);
      qrPollTimer = null;
    }
  }

  async function startQrSession() {
    stopQrPoll();
    $('qr-status').textContent = '正在请求安全扫码授权…';
    $('qr-token-box').textContent = '生成中…';
    try {
      const res = await call('qr_create');
      qrScanUrl = res.scanUrl || '';
      $('qr-token-box').textContent = qrScanUrl;
      $('qr-status').textContent = '等待手机扫码确认授权（有效期 5 分钟）…';
      qrPollTimer = setInterval(async () => {
        if (!$('account-dialog').open) {
          stopQrPoll();
          return;
        }
        try {
          const poll = await call('qr_poll', { qr_token: res.qrToken });
          if (poll.status === 'confirmed' && poll.user) {
            stopQrPoll();
            setAccount(poll.user);
            $('account-dialog').close();
            if (poll.user.must_change_password) openPasswordDialog(true);
            await render();
          } else if (poll.status === 'expired') {
            stopQrPoll();
            $('qr-status').textContent = '授权请求已过期，请点击「刷新二维码」。';
          }
        } catch {}
      }, 2500);
    } catch (error) {
      $('qr-status').textContent = errText(error);
    }
  }

  function openAuthDialog(tab = 'login') {
    $('login-error').textContent = '';
    $('register-error').textContent = '';
    switchAuthTab(tab);
    if (!$('account-dialog').open) $('account-dialog').showModal();
  }

  function openPasswordDialog(forced = false) {
    $('password-error').textContent = '';
    $('current-password-wrap').hidden = Boolean(forced);
    $('current-password').required = !forced;
    $('password-cancel').hidden = Boolean(forced);
    $('password-dialog').showModal();
  }

  // ===== Shared Rich Modals =====
  async function openTaskPrModal(taskId) {
    const dialog = $('task-pr-dialog');
    const body = $('task-pr-body');
    $('task-pr-title').textContent = `加载任务 #${taskId} 详情…`;
    $('task-pr-meta').textContent = '';
    body.replaceChildren(el('p', { className: 'muted', text: '正在拉取任务关联提交、变更文件与讨论…' }));
    if (!dialog.open) dialog.showModal();

    try {
      const data = await act('task', { id: taskId });
      const task = data.task;
      const commits = data.commits || [];
      const changedFiles = data.changedFiles || [];
      const comments = data.comments || [];
      const readOnly = task.project_status === 'ended';

      $('task-pr-title').textContent = `#${task.issue_index || task.id} ${task.title}`;
      $('task-pr-meta').textContent = `所属项目：${task.project_name}${task.required_specialty_label ? ` · 职能：${task.required_specialty_label}` : ''} · 负责人：${task.assignee_name || '待认领'} · 状态：${TASK_STATE_LABELS[task.status] || task.status} · 截止：${task.due_date || '未限定'}`;

      body.replaceChildren();
      if (task.description) {
        body.append(el('div', 'banner-box', el('strong', { text: '任务描述与要求' }), el('p', { text: task.description })));
      }

      // Task Status Controls
      if (!readOnly) {
        const ctrlRow = el('div', 'toolbar');
        if (task.status === 'open' && !task.assignee_id && user.role !== 'empty') {
          ctrlRow.append(
            btn('🙋 我来认领此任务', async () => {
              await act('claim', { id: task.id });
              await openTaskPrModal(task.id);
              await render();
            }, 'accent'),
          );
        }
        if (task.assignee_id === user.id || user.role === 'admin') {
          for (const [nextSt, label] of [
            ['in_progress', '标记为：进行中'],
            ['review', '提交进入：待评审'],
            ['done', '标记为：已完成'],
          ]) {
            if (task.status !== nextSt) {
              ctrlRow.append(
                btn(label, async () => {
                  await act('task_status', { id: task.id, status: nextSt });
                  await openTaskPrModal(task.id);
                  await render();
                }),
              );
            }
          }
        }
        if (ctrlRow.children.length) body.append(ctrlRow);
      }

      // Retroactive commit binding
      if (!readOnly) {
        const linkRow = el('div', 'toolbar');
        const commitSelect = el('select');
        commitSelect.add(new Option('选择项目已有提交补关联到此任务…', ''));
        try {
          const hist = await act('project_commits', { id: task.project_id });
          for (const c of hist.commits || []) {
            commitSelect.add(new Option(`${c.shortSha} · ${c.message} (${c.authorName})`, c.sha));
          }
        } catch {}
        linkRow.append(
          commitSelect,
          btn('🔗 关联提交到任务', async () => {
            if (!commitSelect.value) return;
            await act('link_commit', { id: task.id, sha: commitSelect.value });
            await openTaskPrModal(task.id);
          }),
        );
        body.append(linkRow);
      }

      // Commits List
      body.append(el('h3', { text: `📌 已关联提交记录 (${commits.length} 次)` }));
      if (!commits.length) {
        body.append(el('p', { className: 'muted', text: '暂未关联提交记录。可在上方手动关联已有提交，或在本地提交时勾选关联本任务。' }));
      } else {
        for (const c of commits) {
          body.append(
            el(
              'div',
              'team-row',
              el(
                'div',
                '',
                el('div', 'toolbar', pill(c.shortSha, 'pill-info'), el('strong', { text: c.message })),
                el('div', { className: 'muted', text: `提交人：${c.authorName} · ${formatDate(c.date)} · 涉及 ${(c.files || []).length} 个文件` }),
              ),
              btn('查看本次提交 Diff', async () => {
                const diffRes = await act('commit_diff', { id: task.project_id, sha: c.sha });
                diffOutput.replaceChildren(renderDiffDom(diffRes.diffText));
              }, 'btn-sm'),
            ),
          );
        }
      }

      // Aggregated Changed Files
      body.append(el('h3', { text: `📂 累计变更文件汇总 (${changedFiles.length} 个)` }));
      const diffOutput = el('pre', { className: 'banner-box', text: '点击上方提交或下方文件右侧按钮，在此查看代码/图纸变更对比…' });
      for (const f of changedFiles) {
        body.append(
          el(
            'div',
            'team-row',
            el(
              'div',
              '',
              el('strong', { text: f.path }),
              el('div', { className: 'muted', text: `${f.latestStatus} · 最近版本 ${f.lastCommitShortSha} · 累计修改 ${f.commitCount} 次` }),
            ),
            el(
              'div',
              'toolbar',
              btn('查看文件 Diff', async () => {
                const diffRes = await act('commit_diff', { id: task.project_id, sha: f.lastCommitSha, path: f.path });
                diffOutput.replaceChildren(renderDiffDom(diffRes.diffText));
              }, 'btn-sm'),
              f.cadJob?.id && f.cadJob?.status === 'completed'
                ? btn('三维预览', async () => {
                    await (await import('./cad-preview.js')).showModel(f.cadJob.id, f.path, {
                      projectId: task.project_id,
                      modelPath: f.path,
                      commitSha: f.lastCommitSha,
                      writable: !readOnly,
                    });
                  }, 'btn-sm accent')
                : null,
            ),
          ),
        );
      }
      body.append(diffOutput);

      // Discussion Comments
      body.append(el('h3', { text: `💬 任务评审与讨论 (${comments.length})` }));
      for (const cm of comments) {
        body.append(
          el(
            'div',
            'banner-box',
            el('div', 'toolbar', el('strong', { text: cm.author_name }), cm.commit_sha ? pill(cm.commit_sha.slice(0, 7), 'pill-muted') : null, el('span', { className: 'muted', text: formatDate(cm.created_at) })),
            el('p', { text: cm.content }),
          ),
        );
      }
      if (!readOnly) {
        const cmInput = el('textarea', { rows: 2, placeholder: '输入设计评审意见或协作说明…' });
        body.append(
          cmInput,
          btn('发表任务评论', async () => {
            if (!cmInput.value.trim()) return;
            await act('comment', { id: task.id, body: cmInput.value.trim() });
            await openTaskPrModal(task.id);
          }, 'accent'),
        );
      }
    } catch (error) {
      body.replaceChildren(el('p', { className: 'form-error', text: errText(error) }));
    }
  }

  async function openFilePreviewModal(pid, filePath, refName = 'HEAD', isReadOnly = false) {
    const dialog = $('preview-dialog');
    const body = $('preview-body');
    $('preview-title').textContent = `预览：${filePath}`;
    $('preview-meta').textContent = '正在加载文件内容…';
    body.replaceChildren(el('p', { className: 'muted', text: '正在提取文件并按格式渲染…' }));
    if (!dialog.open) dialog.showModal();

    try {
      const res = await act('file_preview', { id: pid, path: filePath, ref_name: refName });
      $('preview-meta').textContent = `${res.filename} · ${formatBytes(res.size)}${res.encoding ? ` · 编码 ${res.encoding}` : ''}`;
      $('preview-download').onclick = () => saveToDisk(res.downloadUrl, res.filename, (message) => {
        if (dialog.open) $('preview-meta').textContent = message;
        else feedback(message);
      });

      body.replaceChildren();
      if (res.kind === 'markdown') {
        body.append(el('div', 'team-card', renderMarkdownDom(res.content)));
      } else if (res.kind === 'docx') {
        body.append(sanitizeDocxDom(res.html));
      } else if (res.kind === 'spreadsheet') {
        body.append(renderSpreadsheetDom(res.sheets));
      } else if (res.kind === 'code') {
        body.append(renderCodeDom(res.content, res.language));
      } else if (res.kind === 'pdf') {
        body.append(
          el('div', 'banner-box', el('strong', { text: 'PDF 文本提取预览（完整版式请点击右上角下载保存到本地打开）' })),
          el('pre', { text: res.extractedText || '该 PDF 为纯扫描图片件，未提取到可选中文字；请点击右上角「下载保存到本地」查看。' }),
        );
      } else if (res.kind === 'image') {
        const blobUrl = await fetchAuthBlobUrl(res.rawUrl);
        body.append(el('img', { src: blobUrl, alt: res.filename, className: 'preview-img' }));
      } else {
        body.append(
          el(
            'div',
            'banner-box',
            el('strong', { text: '专有/大型二进制格式提示' }),
            el('p', { text: res.message || '请点击右上角下载原件在本地专业软件中打开。' }),
          ),
        );
      }
      void isReadOnly;
    } catch (error) {
      body.replaceChildren(el('p', { className: 'form-error', text: errText(error) }));
    }
  }

  async function openAiShareModal(shareId, canManageProject = false) {
    const dialog = $('ai-share-dialog');
    const body = $('ai-share-body');
    $('ai-share-title').textContent = 'AI 共享对话详情';
    $('ai-share-meta').textContent = '正在加载…';
    body.replaceChildren(el('p', { className: 'muted', text: '读取对话记录中…' }));
    if (!dialog.open) dialog.showModal();

    try {
      const { share } = await act('ai_share_detail', { id: shareId });
      const visLabels = {
        project_members: '仅本项目成员可见',
        all_logged_in: '所有登录用户可见',
        empty_accounts: '所有空账号可见',
      };
      $('ai-share-title').textContent = share.title;
      $('ai-share-meta').textContent = `${share.source_label} · 平台 ${share.platform} · ${visLabels[share.visibility_scope] || share.visibility_scope}${share.visibility_locked ? ' 🔒(已被管理员锁定)' : ''}`;

      body.replaceChildren();
      if (share.approval_status === 'pending') {
        body.append(el('div', 'banner-box banner-warn', el('strong', { text: '⏳ 该共享内容当前处于「待组长审批」状态，审批通过后全组可见。' })));
      }
      if (share.render_mode === 'link_card') {
        body.append(
          el(
            'div',
            'banner-box banner-warn',
            el('strong', { text: '🌐 外链降级卡片（暂未抓到静态网页正文）' }),
            el('p', { text: share.fallback_reason_zh || share.summary_text }),
            share.source_url
              ? el('a', { href: share.source_url, target: '_blank', rel: 'noopener noreferrer', text: `前往外部链接查看：${share.source_url}` })
              : null,
          ),
        );
      } else {
        const thread = el('div', 'chat-thread');
        for (const msg of share.messages || []) {
          const isUser = msg.role === 'user';
          thread.append(
            el(
              'div',
              `chat-bubble ${isUser ? 'chat-user' : 'chat-assistant'}`,
              el('div', { className: 'muted', text: isUser ? '🙋 工程师提问' : `🤖 ${share.platform} 解答` }),
              renderMarkdownDom(msg.content),
            ),
          );
        }
        body.append(thread);
      }

      // Snapshot supplement for creator/leader/admin
      if (share.creator_id === user.id || canManageProject || user.role === 'admin') {
        const snapBox = el('details', 'banner-box');
        snapBox.append(el('summary', { style: 'cursor:pointer;font-weight:600;', text: '📋 补充或更新对话快照正文（支持应用内气泡直接阅读）' }));
        const snapArea = el('textarea', { rows: 4, value: share.snapshot_raw || '', placeholder: '在此粘贴 ChatGPT / DeepSeek / Claude / Gemini 多轮问答正文…' });
        snapBox.append(
          snapArea,
          btn('保存快照正文', async () => {
            if (!snapArea.value.trim()) return;
            await act('update_ai_share_snapshot', { id: share.id, snapshot_raw: snapArea.value });
            await openAiShareModal(share.id, canManageProject);
            await render();
          }, 'accent'),
        );
        body.append(snapBox);
      }
    } catch (error) {
      body.replaceChildren(el('p', { className: 'form-error', text: errText(error) }));
    }
  }

  async function renderAdminPage() {
    const { createAdminModule } = await import('./admin.js');
    if (user?.role !== 'admin') return el('p', { className: 'muted', text: '请使用管理员账号进入。' });
    adminModule ||= createAdminModule({
      act,
      feedback,
      render,
      openProjectById: (pid) => {
        projectId = pid;
        view = 'tasks';
        dirPath = '';
        selectPage('projects');
      },
    });
    return adminModule.renderAdminCenter();
  }

  // ===== Main Views =====
  async function render() {
    const version = ++generation;
    activeSubViewState = null;
    if (page === 'git') return;
    feedback();
    const root = $('team-content');
    const key = `${accountGeneration}:${page}:${page === 'projects' ? projectId ?? '' : ''}`;
    if (renderedKey !== key) root.replaceChildren();

    $('team-title').textContent =
      {
        projects: '机械研发协同工作台',
        tasks: '我的个人设计任务',
        ai_public: '跨项目 AI 技术分享广场',
        notifications: '提醒与分级催促中心',
        admin: '系统管理员治理中心',
      }[page] || '机械研发协同工作台';

    const roleHint = {
      empty: '空账号状态（可新建项目成为组长、申请开放项目或查阅归档）',
      member: '项目成员（认领任务、同步图纸与上传每日进度）',
      leader: '项目组长（统筹任务、审批成员与监控每日进度）',
      admin: '系统管理员（全局监管项目、账号、邀请码与存储策略）',
    };
    $('team-subtitle').textContent = user ? `${user.name} · ${roleHint[user.role] || ''}` : '请登录或使用团队邀请码注册';

    if (!user) {
      const card = el('section', 'team-card');
      card.append(
        el('h2', { text: '欢迎使用 MTGit 机械设计桌面工作台' }),
        el('p', { text: '专为机械工程团队打造的零命令协同客户端：支持三维零件版本同步、PR 级任务跟踪、AI 设计方案分享与每日进度汇报。' }),
        el('div', 'toolbar', btn('🔑 账号密码登录 / 扫码登录', () => openAuthDialog('login'), 'accent'), btn('✨ 邀请码注册新账号', () => openAuthDialog('register')), btn('💻 离线打开已有本地仓库', () => selectPage('git'))),
      );
      root.replaceChildren(card);
      return;
    }

    if (user.must_change_password) {
      const card = el('section', 'team-card');
      card.append(
        el('h2', { text: '首次登录安全提示：请先修改初始密码' }),
        el('p', { text: '管理员为您创建账号时设置了初始密码，修改为个人常用密码后即可开启协同功能。' }),
        btn('立即设置新密码', () => openPasswordDialog(true), 'accent'),
      );
      root.replaceChildren(card);
      return;
    }

    feedback('正在同步工作台数据…');
    try {
      let content;
      if (page === 'projects') content = await renderProjectsPage(version);
      else if (page === 'tasks') content = await renderTasksPanel(null, false);
      else if (page === 'ai_public') content = await renderPublicAiPage();
      else if (page === 'admin') content = await renderAdminPage();
      else content = await renderNotificationsPage();

      if (version === generation) {
        root.replaceChildren(content);
        renderedKey = `${accountGeneration}:${page}:${page === 'projects' ? projectId ?? '' : ''}`;
        feedback();
      }
    } catch (error) {
      if (version !== generation) return;
      feedback(errText(error), true);
    }
  }

  async function renderProjectsPage(version) {
    const wrap = el('div');
    const projRes = await act('projects');
    if (version !== generation) return;

    // Pending Invitations Banner
    const invitationHost = el('div', { hidden: true });
    wrap.append(invitationHost);
    void act('my_invitations', {}, true).then(({ invitations }) => {
      if (version !== generation || !invitations?.length) return;
      const invBox = el('section', 'banner-box banner-warn', el('strong', { text: `📩 您收到 ${invitations.length} 条来自组长的项目邀请：` }));
      for (const inv of invitations) {
        invBox.append(
          el(
            'div',
            'team-row',
            el('div', '', el('strong', { text: inv.project_name }), el('span', { className: 'muted', text: ` · 由 ${inv.inviter_name} 邀请加入` })),
            el(
              'div',
              'toolbar',
              btn('接受并加入', async () => {
                const res = await act('respond_invitation', { id: inv.id, accept: true });
                if (res.updatedRole) user.role = res.updatedRole;
                setAccount(user);
                projectId = inv.project_id;
                view = 'tasks';
                dirPath = '';
                await render();
              }, 'btn-sm accent'),
              btn('婉拒', async () => {
                await act('respond_invitation', { id: inv.id, accept: false });
                await render();
              }, 'btn-sm'),
            ),
          ),
        );
      }
      invitationHost.replaceChildren(invBox);
      invitationHost.hidden = false;
    }).catch(() => {});

    // Empty Account Onboarding Guide
    if (user.role === 'empty') {
      wrap.append(
        el(
          'div',
          'banner-box',
          el('div', 'toolbar', el('strong', { text: '👋 您当前为空账号状态，可选择以下方式开始协作：' }), btn('➕ 创建我自己的新项目（自动成为组长）', openCreateProjectDialog, 'btn-sm accent')),
          el('p', { className: 'muted', text: '也可在下方「开放申请的进行中项目」点击“申请加入”，或只读查阅已归档的历史项目。' }),
        ),
      );
    }

    const groups = [
      ['我参与的项目', projRes.myProjects || []],
      ['开放申请的进行中项目', projRes.openProjects || []],
      ['已结束归档项目（全员只读）', projRes.endedProjects || []],
    ];
    const all = groups.flatMap((g) => g[1]);
    const current = all.find((p) => p.id === projectId) || all[0];
    projectId = current?.id;

    const layout = el('div', 'project-layout');
    const sidebarCard = el('section', 'team-card');
    sidebarCard.append(el('h2', { text: '项目空间目录' }));
    const search = el('input', { type: 'search', placeholder: '查找项目名称…' });
    const listWrap = el('div', 'team-list');

    function drawSidebar() {
      listWrap.replaceChildren();
      for (const [label, arr] of groups) {
        const filtered = arr.filter((p) => p.name.toLowerCase().includes(search.value.toLowerCase()));
        if (!filtered.length) continue;
        listWrap.append(el('div', { className: 'muted', style: 'margin-top:6px;font-weight:700;', text: `${label} (${filtered.length})` }));
        for (const p of filtered) {
          const itemBtn = btn(p.name, () => {
            if (projectId === p.id) return;
            projectId = p.id;
            view = 'tasks';
            dirPath = '';
            void render();
          });
          itemBtn.setAttribute('aria-current', String(p.id === projectId));
          listWrap.append(itemBtn);
        }
      }
      if (!listWrap.children.length) listWrap.append(el('p', { className: 'muted', text: '暂无可显示项目，可点击右上角「新建项目空间」。' }));
    }
    search.oninput = drawSidebar;
    sidebarCard.append(search, listWrap);
    drawSidebar();
    layout.append(sidebarCard);

    if (!current) {
      layout.append(
        el(
          'section',
          'team-card',
          el('h2', { text: '暂无项目空间' }),
          el('p', { className: 'muted', text: '点击下方按钮创建您的首个机械设计协同项目，系统会自动创建底层托管仓库并为您开通组长权限。' }),
          btn('➕ 立即新建项目空间', openCreateProjectDialog, 'accent'),
        ),
      );
      wrap.append(layout);
      return wrap;
    }

    const proj = current;
    const projectRole = proj.my_project_role;
    const isReadOnly = proj.status === 'ended' || projectRole === 'readonly_open' || projectRole === 'readonly_ended';
    const canManage = user.role === 'admin' || projectRole === 'leader';

    const detailCard = el('section', 'team-card');
    const roleLabelMap = { admin: '管理员全局', leader: '项目组长', member: '项目成员', readonly_open: '开放浏览', readonly_ended: '归档只读' };

    detailCard.append(
      el(
        'div',
        'toolbar',
        el('h2', { text: proj.name }),
        proj.status === 'ended' ? pill('已结束归档 · 全员只读', 'pill-muted') : pill(roleLabelMap[projectRole] || '协作中', 'pill-info'),
      ),
      proj.description ? el('p', { className: 'muted', text: proj.description }) : null,
    );

    if (proj.status === 'ended') {
      detailCard.append(el('div', 'banner-box banner-warn', el('strong', { text: '📦 该项目已结束归档，当前处于全员只读查看状态，不可提交修改、发布任务或审批变更。' })));
    }

    const actionBar = el('div', 'toolbar');
    actionBar.append(
      btn('💻 同步/克隆到本地工作区', async () => {
        const gProj = await act('git_project', { id: proj.id, name: proj.name });
        await openProjectGit(gProj);
      }, 'accent'),
    );

    if (projectRole === 'readonly_open' && proj.status === 'active') {
      actionBar.append(
        btn('🙋 申请加入此项目', async () => {
          const msg = await promptNoteModal(`申请加入「${proj.name}」`, '申请加入本项目参与机械设计研发');
          if (msg === null) return;
          const res = await act('request_access', { id: proj.id, message: msg });
          feedback(res.message);
          await render();
        }),
      );
    }
    detailCard.append(actionBar);

    const subTabs = el('div', 'toolbar tabbar');
    const subContentHost = el('div', '');
    const tabBtnMap = new Map();

    async function loadSubContent() {
      const svGen = ++subGeneration;
      const active = () => version === generation && svGen === subGeneration;
      const tab = view;
      for (const [k, btnEl] of tabBtnMap.entries()) {
        btnEl.setAttribute('aria-pressed', String(view === k));
      }
      subContentHost.replaceChildren(el('p', { className: 'muted', text: '正在加载板块内容…' }));
      try {
        let panel;
        if (tab === 'tasks') {
          const { tasks } = await act('tasks', { id: proj.id }, true);
          if (!active()) return;
          panel = await renderTasksPanel(proj.id, isReadOnly, canManage, tasks || []);
        } else if (tab === 'files') panel = await renderFilesPanel(proj, isReadOnly, canManage);
        else if (tab === 'progress') panel = await renderProgressPanel(proj, isReadOnly, canManage);
        else if (tab === 'ai') panel = await renderProjectAiPanel(proj, isReadOnly, canManage);
        else {
          const info = await act('project', { id: proj.id }, true);
          if (!active()) return;
          const canEdit = info.myProjectRole === 'admin' || info.myProjectRole === 'leader';
          panel = await renderSettingsPanel(info.project, info.members || [], canEdit, info.isReadOnly, info.specialtyDefs || []);
        }
        if (active()) {
          subContentHost.replaceChildren(panel);
        }
      } catch (err) {
        if (active()) {
          subContentHost.replaceChildren(
            el('p', { className: 'form-error', text: errText(err) }),
            btn('重试加载', () => void loadSubContent(), 'btn-sm'),
          );
        }
      }
    }

    activeSubViewState = { projectId: proj.id, reload: loadSubContent };

    for (const [key, label] of [
      ['tasks', '📋 设计任务 (PR视图)'],
      ['files', '🗂️ 图纸与在线预览'],
      ['progress', '📸 每日进度与催促'],
      ['ai', '🤖 AI 共享对话'],
      ['settings', canManage ? '⚙️ 成员审批与项目设置' : '👥 成员名单'],
    ]) {
      const tb = btn(label, () => {
        if (view === key && subContentHost.childElementCount > 0) return;
        view = key;
        void loadSubContent();
      });
      tb.setAttribute('aria-pressed', String(view === key));
      tabBtnMap.set(key, tb);
      subTabs.append(tb);
    }
    detailCard.append(subTabs, subContentHost);
    layout.append(detailCard);
    wrap.append(layout);
    void loadSubContent();
    return wrap;
  }

  function appendTaskCreator(creatorBox, pid, members, specialtyDefs) {
    const titleIn = el('input', { placeholder: '任务名称（如：主凸轮机构计算与绘制 / 机身主体结构建模）' });
    const descIn = el('textarea', { rows: 2, placeholder: '任务设计要求或公差标准…' });
    const specSel = el('select');
    specSel.add(new Option('职能：自动识别（根据任务描述匹配）', ''));
    for (const sd of specialtyDefs) {
      specSel.add(new Option(`职能：${sd.icon || ''} ${sd.name}`, sd.code));
    }
    const assigneeSel = el('select');
    assigneeSel.add(new Option('不指定（放入通用待认领池）', ''));
    for (const m of members) {
      const specs = (m.specialtyLabels || []).join('/');
      assigneeSel.add(new Option(`${m.name} (${m.project_role === 'leader' ? '组长' : '成员'}${specs ? ` · ${specs}` : ''})`, String(m.id)));
    }
    const autoAssignChk = el('input', { type: 'checkbox', checked: true });
    const prioSel = el('select');
    for (const [k, l] of Object.entries(TASK_PRIORITY_LABELS)) prioSel.add(new Option(`优先级：${l}`, k));
    prioSel.value = 'normal';
    const dueIn = el('input', { type: 'date' });

    creatorBox.append(
      el('div', 'form-grid', titleIn, specSel, assigneeSel, prioSel, dueIn),
      el('label', 'inline-check', autoAssignChk, '🤖 未手工选人时，按组内身份（如设计/凸轮/电控/辅助）及负载自动指派最佳负责人'),
      descIn,
      btn('发布设计任务', async () => {
        if (!titleIn.value.trim()) return feedback('请填写任务名称。', true);
        const res = await act('create_task', {
          id: pid,
          title: titleIn.value.trim(),
          description: descIn.value.trim(),
          assignee_id: assigneeSel.value ? Number(assigneeSel.value) : null,
          required_specialty: specSel.value || null,
          auto_assign: !assigneeSel.value && autoAssignChk.checked,
          priority: prioSel.value,
          due_date: dueIn.value || '',
        });
        feedback(res.message);
        await render();
      }, 'accent'),
    );
  }

  async function renderTasksPanel(pid, isReadOnly, canManage = false, cachedTasks) {
    const panel = pid ? el('div', '', '') : el('section', 'team-card', el('h2', { text: '我的个人任务清单' }));
    if (pid && canManage && !isReadOnly) {
      const creatorBox = el('details', 'banner-box');
      creatorBox.append(el('summary', { style: 'cursor:pointer;font-weight:700;', text: '➕ 创建/指派新设计任务（支持按组内身份自动分配）' }));
      let formMounted = false;
      creatorBox.addEventListener('toggle', async () => {
        if (!creatorBox.open || formMounted) return;
        formMounted = true;
        const loading = el('p', { className: 'muted', text: '正在加载项目成员…' });
        creatorBox.append(loading);
        try {
          const info = await act('project', { id: pid }, true);
          if (info.isReadOnly || (info.myProjectRole !== 'admin' && info.myProjectRole !== 'leader')) {
            loading.textContent = '当前项目不支持创建任务。';
            return;
          }
          appendTaskCreator(creatorBox, pid, info.members || [], info.specialtyDefs || []);
          loading.remove();
        } catch (error) {
          formMounted = false;
          loading.remove();
          feedback(errText(error), true);
        }
      });
      panel.append(creatorBox);
    }
    const tasks = cachedTasks ?? (await act('my_tasks')).tasks;
    if (pid && canManage && !isReadOnly && (tasks || []).some((t) => t.status === 'open' && !t.assignee_id)) {
      panel.append(
        el(
          'div',
          'toolbar',
          btn('🤖 一键按组内身份智能派发待认领池任务', async () => {
            const res = await act('auto_assign_tasks', { id: pid, assign_existing_open: true });
            feedback(res.message);
            await render();
          }, 'btn-sm accent'),
        ),
      );
    }
    if (!tasks?.length) {
      panel.append(el('p', { className: 'muted', text: pid ? '该项目暂未发布设计任务。' : '您名下暂无分配或认领的设计任务。' }));
      return panel;
    }

    for (const t of tasks) {
      const meta = [
        t.project_name ? `项目：${t.project_name}` : null,
        `负责人：${t.assignee_name || '通用待认领'}`,
        `优先级：${TASK_PRIORITY_LABELS[t.priority] || t.priority}`,
        t.due_date ? `截止：${t.due_date}` : null,
      ].filter(Boolean).join(' · ');

      const rowBtns = el('div', 'toolbar');
      if (!isReadOnly && t.status === 'open' && !t.assignee_id && user.role !== 'empty') {
        rowBtns.append(btn('🙋 一键认领', async () => {
          await act('claim', { id: t.id });
          await render();
        }, 'btn-sm accent'));
      }
      rowBtns.append(btn('查看任务 / 提交(PR)', () => void openTaskPrModal(t.id), 'btn-sm'));

      panel.append(
        el(
          'div',
          'team-row',
          el(
            'div',
            '',
            el(
              'div',
              'toolbar',
              pill(`#${t.issue_index || t.id}`, 'pill-muted'),
              t.required_specialty_label ? pill(`🏷️ ${t.required_specialty_label}`, 'pill-purple') : null,
              el('strong', { text: t.title }),
              pill(TASK_STATE_LABELS[t.status] || t.status, t.status === 'done' ? 'pill-ok' : 'pill-info'),
            ),
            el('div', { className: 'muted', text: meta }),
          ),
          rowBtns,
        ),
      );
    }
    return panel;
  }

  function reloadActiveSubView() {
    if (page === 'projects' && activeSubViewState?.projectId === projectId && activeSubViewState.reload) {
      return activeSubViewState.reload();
    }
    return render();
  }

  async function syncSolidWorksPreviews(pid, target = null) {
    feedback(target ? '正在核对模型提交…' : '正在读取项目总装配体…');
    try {
      const onProgress = new Channel();
      onProgress.onmessage = (message) => feedback(message);
      const result = await invoke('sync_sw_previews', {
        projectId: pid,
        target,
        onProgress,
      });
      if (!target && result.assemblyChoices?.length) {
        choice('选择要生成三维预览的总装配体', result.assemblyChoices.map(path => [path, path]),
          (filePath) => syncSolidWorksPreviews(pid, { filePath, commitSha: result.commitSha }));
        feedback();
        return;
      }
      if (result.converted > 0 && page === 'projects' && projectId === pid && view === 'files') {
        reads.delete(readKey('files', { id: projectId, path: dirPath }));
        await reloadActiveSubView();
      }
      feedback(result.message);
    } catch (error) {
      feedback(errText(error), true);
    }
  }

  async function renderFilesPanel(proj, isReadOnly, canManage) {
    const panel = el('div', '', '');
    const path = dirPath;
    const { entries, commitSha } = await act('files', { id: proj.id, path }, true);

    const navBar = el(
      'div',
      'toolbar',
      el('strong', { text: `当前目录：/${path}` }),
      path
        ? btn('⬆️ 返回上一级', () => {
            dirPath = path.split('/').slice(0, -1).join('/');
            void reloadActiveSubView();
          }, 'btn-sm')
        : null,
      btn('📥 并行下载当前目录', () => saveToDisk(
        `/api/projects/${proj.id}/download-folder?path=${encodeURIComponent(path)}&ref=${encodeURIComponent(commitSha || 'HEAD')}`,
        `${proj.name}.zip`,
      ), 'btn-sm'),
    );
    const hasMissingAssemblyPreview = (entries || []).some(
      (it) => it.type === 'file' && /\.sldasm$/i.test(it.name) && !it.cadJob?.glb_path,
    );
    if (swAvailable && !isReadOnly && hasMissingAssemblyPreview) {
      navBar.append(
        btn('🧊 生成总装配体预览', () => syncSolidWorksPreviews(proj.id), 'btn-sm accent'),
      );
    }
    if (canManage && !isReadOnly) {
      navBar.append(
        btn('🕒 恢复历史版本', async () => {
          const hist = await act('project_commits', { id: proj.id });
          const commits = (hist.commits || []).map((c) => [c.sha, `${c.shortSha} · ${c.message} (${c.authorName})`]);
          choice('选择要恢复的历史版本（会新增一条安全恢复记录）', commits, async (sha) => {
            const res = await act('restore_project', { id: proj.id, commit_sha: sha, confirmed: true });
            await render();
            return res.message;
          });
        }, 'btn-sm'),
      );
    }
    panel.append(navBar);

    if (!entries?.length) {
      panel.append(el('p', { className: 'muted', text: '该目录下暂无文件，请通过「本地图纸同步」推送或网页批量上传。' }));
      return panel;
    }

    const frag = document.createDocumentFragment();
    for (const item of entries) {
      const isDir = item.type === 'dir';
      const isModel = /\.(sldprt|sldasm|step|stp|iges|igs|stl|glb|obj)$/i.test(item.name);
      const isSw = /\.(sldprt|sldasm)$/i.test(item.name);
      const hasGlb = Boolean(item.cadJob?.glb_path);
      const ready = item.cadJob?.status === 'completed' && item.cadJob?.id && hasGlb;
      const btns = el('div', 'toolbar');

      if (isDir) {
        btns.append(btn('打开文件夹', () => {
          dirPath = item.path || [path, item.name].filter(Boolean).join('/');
          void reloadActiveSubView();
        }, 'btn-sm'));
        btns.append(btn('下载 ZIP', () => saveToDisk(
          `/api/projects/${proj.id}/download-folder?path=${encodeURIComponent(item.path)}&ref=${encodeURIComponent(commitSha || 'HEAD')}`,
          `${item.name}.zip`,
        ), 'btn-sm'));
      } else {
        btns.append(btn('📄 在线直读', () => void openFilePreviewModal(proj.id, item.path, commitSha || 'HEAD', isReadOnly), 'btn-sm'));
        if (ready) {
          btns.append(btn('🧊 三维看图/批注', async () => {
            await (await import('./cad-preview.js')).showModel(item.cadJob.id, item.name, {
              projectId: proj.id,
              modelPath: item.path,
              commitSha: item.cadJob.commit_sha || commitSha,
              writable: !isReadOnly,
            });
          }, 'btn-sm accent'));
        } else if (!isReadOnly && isModel && commitSha) {
          if (isSw && swAvailable) {
            btns.append(btn('🧊 本机 SolidWorks 转三维', () => syncSolidWorksPreviews(proj.id, {
              filePath: item.path,
              commitSha,
            }), 'btn-sm accent'));
          } else {
            btns.append(btn(item.cadJob?.status === 'failed' ? '重试三维转换' : isSw ? '提取元数据/触发转换' : '生成三维预览', async () => {
              await act('convert_model', { id: proj.id, path: item.path, sha: commitSha });
              await reloadActiveSubView();
              feedback('已推入三维模型转换队列，请稍后刷新查看。');
            }, 'btn-sm'));
          }
        }
        btns.append(btn('下载', () => saveToDisk(
          `/api/projects/${proj.id}/raw-file?path=${encodeURIComponent(item.path)}&ref=${encodeURIComponent(commitSha || 'HEAD')}`,
          item.name,
        ), 'btn-sm'));
      }

      if (canManage && !isReadOnly) {
        btns.append(btn('删除', async () => {
          if (!window.confirm(`确认从当前版本中删除「${item.path}」吗？（历史版本中仍可找回）`)) return;
          await act('delete_project_path', { id: proj.id, path: item.path, confirmed: true });
          await reloadActiveSubView();
        }, 'btn-sm btn-danger'));
      }

      const detailText = isDir
        ? '文件夹'
        : `${formatBytes(item.size)}${item.isLfs ? ' · LFS 大文件' : ''}${ready ? ' · 三维视图就绪' : isSw && item.cadJob?.status === 'completed' ? ' · 需在装有 SolidWorks 的电脑补全三维网格' : item.cadJob ? ` · 转换状态：${item.cadJob.status}` : ''}${item.annotationCount ? ` · 📌 ${item.annotationCount}条批注` : ''}`;
      frag.append(
        el('div', 'team-row', el('div', '', el('strong', { text: isDir ? `📁 ${item.name}` : item.name }), el('div', { className: 'muted', text: detailText })), btns),
      );
    }
    panel.append(frag);
    return panel;
  }

  async function renderProgressPanel(proj, isReadOnly, canManage) {
    const panel = el('div', '', '');
    const [{ members, isWorkdayToday, ruleMode }, { items }] = await Promise.all([
      act('progress_status', { id: proj.id }),
      act('progress', { id: proj.id }),
    ]);

    panel.append(
      el(
        'div',
        'banner-box',
        el('strong', { text: `📊 今日成员进度打卡监测（规则：${ruleMode === 'natural' ? '自然日' : '工作日'} · ${isWorkdayToday ? '今日需提交' : '今日休息日'}）` }),
      ),
    );

    const grid = el('div', 'grid-3');
    for (const m of members || []) {
      const missing = Boolean(m.missingToday);
      const box = el(
        'div',
        `stat-box`,
        el('div', 'toolbar', el('strong', { text: m.name }), missing ? pill(`⚠️ 今日未传${m.consecutiveMissing > 1 ? ` · 连缺${m.consecutiveMissing}日` : ''}`, 'pill-warn') : pill('✅ 今日已传', 'pill-ok')),
        el('div', { className: 'muted', text: m.lastReportDate ? `最近打卡：${m.lastReportDate}` : '暂未上传记录' }),
      );
      if (missing && !isReadOnly && (canManage || proj.allow_member_urge) && m.userId !== user.id) {
        box.append(
          btn('🔔 一键分级催促', async () => {
            const msg = await promptNoteModal(`向「${m.name}」发送催促留言（可选）`, '请尽快上传今日设计工作进度与模型进展！');
            if (msg === null) return;
            const res = await act('urge', { id: proj.id, target_user_id: m.userId, message: msg });
            feedback(res.message);
          }, 'btn-sm'),
        );
      }
      grid.append(box);
    }
    panel.append(grid);

    if (!isReadOnly) {
      const formBox = el('div', 'banner-box');
      const uploadedMedia = [];
      const mediaPreviewBar = el('div', 'toolbar');
      const txt = el('textarea', { rows: 3, placeholder: '记录今日完成的设计内容、遇到的问题或图纸校对结论…' });
      const dateIn = el('input', { type: 'date' });

      const pickMediaBtn = btn('📎 选择本地照片/现场视频附图', async () => {
        const picked = await invoke('choose_local_files', { title: '选择进度图片或现场视频' });
        for (const fp of picked || []) {
          try {
            const up = await act('upload_progress_media', { file_path: fp });
            uploadedMedia.push({ url: up.url, kind: up.kind, filename: up.filename });
            mediaPreviewBar.append(pill(`${up.kind === 'video' ? '🎬' : '🖼️'} ${up.filename}`, 'pill-info'));
          } catch {}
        }
      });

      formBox.append(
        el('strong', { text: '📸 提交今日工作进度（支持图文/补传）' }),
        txt,
        mediaPreviewBar,
        el(
          'div',
          'toolbar',
          pickMediaBtn,
          el('label', 'inline-check', el('span', { className: 'muted', text: '补传指定日期(默认今天)：' }), dateIn),
          btn('存为草稿', async () => {
            await act('publish_progress', {
              id: proj.id,
              content: txt.value.trim(),
              report_date: dateIn.value || null,
              is_draft: true,
              media: uploadedMedia,
            });
            await render();
          }),
          btn('立即发布今日进度', async () => {
            if (!txt.value.trim() && !uploadedMedia.length) return feedback('请填写文字说明或附带照片/视频。', true);
            await act('publish_progress', {
              id: proj.id,
              content: txt.value.trim(),
              report_date: dateIn.value || null,
              is_draft: false,
              media: uploadedMedia,
            });
            await render();
          }, 'accent'),
        ),
      );
      panel.append(formBox);
    }

    for (const item of items || []) {
      let mediaArr = [];
      try { mediaArr = JSON.parse(item.media_json || '[]'); } catch {}
      const thumbGrid = el('div', 'media-thumb-grid');
      for (const m of mediaArr) {
        if (m.kind === 'image' && m.url) {
          const img = el('img', { className: 'progress-thumb', alt: m.filename || '进度照片' });
          void fetchAuthBlobUrl(m.url).then((u) => { img.src = u; }).catch(() => {});
          img.onclick = async () => {
            $('preview-title').textContent = `进度附图：${m.filename || '现场照片'}`;
            $('preview-meta').textContent = `${item.author_name} · ${item.report_date}`;
            $('preview-download').onclick = () => saveToDisk(m.url, m.filename || 'progress.png', (message) => {
              $('preview-meta').textContent = message;
            });
            const u = await fetchAuthBlobUrl(m.url);
            $('preview-body').replaceChildren(el('img', { src: u, alt: m.filename || '进度照片', className: 'preview-img' }));
            $('preview-dialog').showModal();
          };
          thumbGrid.append(img);
        } else if (m.url) {
          thumbGrid.append(btn(`🎬 下载附件 ${m.filename || '视频'}`, () => saveToDisk(m.url, m.filename || 'media.mp4'), 'btn-sm'));
        }
      }
      panel.append(
        el(
          'div',
          'banner-box',
          el(
            'div',
            'toolbar',
            el('strong', { text: item.author_name }),
            el('span', { className: 'muted', text: item.report_date }),
            item.is_draft ? pill('草稿', 'pill-warn') : null,
            item.is_backfill ? pill('补传', 'pill-muted') : null,
          ),
          el('p', { text: item.content }),
          thumbGrid.children.length ? thumbGrid : null,
        ),
      );
    }
    return panel;
  }

  async function renderProjectAiPanel(proj, isReadOnly, canManage) {
    const panel = el('div', '', '');
    const data = await act('project_ai_shares', { id: proj.id });

    if (!isReadOnly && (canManage || data.allowMemberAi)) {
      const addBox = el('details', 'banner-box');
      addBox.append(el('summary', { style: 'cursor:pointer;font-weight:700;', text: `➕ 添加外部 AI 对话到本项目（${canManage ? '直接发布' : '提交后需组长审批'}）` }));
      const titleIn = el('input', { placeholder: '对话标题（例如：行星齿轮齿根弯曲强度校核）' });
      const urlIn = el('input', { placeholder: '外部 AI 分享链接（ChatGPT / Gemini / Claude / DeepSeek）' });
      const snapIn = el('textarea', { rows: 4, placeholder: '粘贴对话内容快照（推荐：即使外链有平台限制也可直接在桌面端与网页气泡渲染）…' });
      const visSel = el('select');
      for (const [k, l] of [
        ['project_members', '可见范围：仅本项目成员'],
        ['all_logged_in', '可见范围：所有登录用户'],
        ['empty_accounts', '可见范围：所有空账号'],
      ]) visSel.add(new Option(l, k));
      if (!canManage) visSel.disabled = true;

      addBox.append(
        el('div', 'form-grid', titleIn, urlIn, visSel),
        snapIn,
        btn('提交共享 AI 对话', async () => {
          if (!urlIn.value.trim() && !snapIn.value.trim()) return feedback('请填写分享链接或粘贴对话快照。', true);
          const res = await act('create_ai_share', {
            id: proj.id,
            title: titleIn.value.trim() || null,
            source_url: urlIn.value.trim() || null,
            snapshot_raw: snapIn.value.trim() || null,
            visibility_scope: visSel.value,
          });
          feedback(res.message);
          await render();
        }, 'accent'),
      );
      panel.append(addBox);
    } else if (!isReadOnly && !data.allowMemberAi) {
      panel.append(el('p', { className: 'muted', text: `本项目暂未开启组员添加 AI 链接${data.allowMemberAiLocked ? '（已被管理员锁定）' : ''}，当前由组长或管理员统一添加分享。` }));
    }

    const shares = data.shares || [];
    if (!shares.length) {
      panel.append(el('p', { className: 'muted', text: '本项目暂无共享 AI 技术讨论记录。' }));
      return panel;
    }

    for (const s of shares) {
      const rowBtns = el('div', 'toolbar');
      rowBtns.append(btn('👁️ 进入查看对话内容', () => void openAiShareModal(s.id, canManage), 'btn-sm accent'));
      if (canManage && !isReadOnly && s.approval_status === 'pending') {
        rowBtns.append(btn('批准发布', async () => { await act('review_ai_share', { id: s.id, decision: 'approved' }); await render(); }, 'btn-sm'));
        rowBtns.append(btn('拒绝', async () => { await act('review_ai_share', { id: s.id, decision: 'rejected' }); await render(); }, 'btn-sm btn-danger'));
      }
      if (canManage && !isReadOnly) {
        rowBtns.append(btn('删除', async () => {
          if (!window.confirm(`确认删除 AI 共享记录「${s.title}」吗？`)) return;
          await act('delete_ai_share', { id: s.id });
          await render();
        }, 'btn-sm btn-danger'));
      }
      panel.append(
        el(
          'div',
          'team-row',
          el(
            'div',
            '',
            el(
              'div',
              'toolbar',
              pill(s.platform, 'pill-info'),
              el('strong', { text: s.title }),
              s.approval_status === 'pending' ? pill('待组长审批', 'pill-warn') : null,
              s.visibility_locked ? pill('🔒管理员已锁定范围', 'pill-dark') : null,
            ),
            el('div', { className: 'muted', text: `${s.source_label} · ${s.summary_text || '点击右侧进入阅读详情'}` }),
          ),
          rowBtns,
        ),
      );
    }
    return panel;
  }

  async function renderSettingsPanel(proj, members, canManage, isReadOnly, specialtyDefs = []) {
    const panel = el('div', '', '');
    panel.append(el('h3', { text: `项目成员与组内专业身份 (${members.length} 人)` }));
    for (const m of members) {
      const curSpecs = Array.isArray(m.specialties) ? [...m.specialties] : [];
      const specBar = el('div', 'spec-badge-row');
      if (canManage && !isReadOnly) {
        for (const sd of specialtyDefs) {
          const pressed = curSpecs.includes(sd.code);
          const chip = el('button', {
            type: 'button',
            className: 'spec-chip',
            title: sd.description || sd.name,
            text: `${sd.icon || ''} ${sd.name}`,
          });
          chip.setAttribute('aria-pressed', String(pressed));
          chip.onclick = async () => {
            const nextSpecs = pressed ? curSpecs.filter((c) => c !== sd.code) : [...curSpecs, sd.code];
            const res = await act('update_member_specialties', { id: proj.id, user_id: m.id, specialties: nextSpecs });
            feedback(res.message);
            await reloadActiveSubView();
          };
          specBar.append(chip);
        }
      } else {
        for (const lbl of m.specialtyLabels || []) {
          specBar.append(pill(lbl, 'pill-purple'));
        }
      }

      panel.append(
        el(
          'div',
          'team-row',
          el(
            'div',
            '',
            el('div', 'toolbar', el('strong', { text: m.name }), el('span', { className: 'muted', text: ` · 在办 ${m.active_task_count || 0} 项 · 加入于 ${formatDate(m.added_at)}` })),
            specBar,
          ),
          el(
            'div',
            'toolbar',
            pill(m.project_role === 'leader' ? '组长' : '成员', m.project_role === 'leader' ? 'pill-purple' : 'pill-info'),
            canManage && !isReadOnly && m.id !== user.id
              ? btn('移出', async () => {
                  if (!window.confirm(`确认将「${m.name}」移出本项目？`)) return;
                  await act('remove_project_member', { id: proj.id, user_id: m.id });
                  await render();
                }, 'btn-sm btn-danger')
              : null,
          ),
        ),
      );
    }

    if (!canManage || isReadOnly) return panel;

    // Specialty Definitions Management Banner (Builtin: 设计 / 凸轮 / 电控 / 辅助 + Custom)
    const specManageBox = el('div', 'banner-box', el('strong', { text: '🏷️ 组内职能身份定义（Agent 自动分配任务时按身份优先指派）' }));
    const specListEl = el('div', 'spec-badge-row');
    for (const sd of specialtyDefs) {
      const chip = el('span', { className: 'pill pill-purple', title: sd.description || '', text: `${sd.icon || ''} ${sd.name}` });
      specListEl.append(chip);
      if (!sd.builtin) {
        specListEl.append(
          btn('✕', async () => {
            if (!window.confirm(`确认删除自定义组内身份「${sd.name}」吗？`)) return;
            await act('delete_project_specialty', { id: proj.id, code: sd.code });
            await reloadActiveSubView();
          }, 'btn-sm btn-danger'),
        );
      }
    }
    const newSpecName = el('input', { placeholder: '新增自定义组内身份（如：仿真 / CNC加工 / 装配）' });
    const newSpecDesc = el('input', { placeholder: '分工职责说明（供 Agent 自动分配参考）' });
    specManageBox.append(
      specListEl,
      el(
        'div',
        'toolbar',
        newSpecName,
        newSpecDesc,
        btn('➕ 新增组内身份', async () => {
          if (!newSpecName.value.trim()) return feedback('请输入组内身份名称。', true);
          const res = await act('add_project_specialty', {
            id: proj.id,
            name: newSpecName.value.trim(),
            description: newSpecDesc.value.trim() || null,
          });
          feedback(res.message);
          await reloadActiveSubView();
        }, 'btn-sm accent'),
      ),
    );
    panel.append(specManageBox);

    // Leader / Admin Invitations & Direct Member Add + Join Requests
    const [{ users }, { requests }, { logs }] = await Promise.all([
      act('user_directory'),
      act('project_join_requests', { id: proj.id }),
      act('project_setting_logs', { id: proj.id }),
    ]);

    const memberSet = new Set(members.map((m) => m.id));
    const candidates = (users || []).filter((u) => !memberSet.has(u.id) && u.role !== 'admin');
    if (candidates.length) {
      const invSel = el('select');
      for (const u of candidates) invSel.add(new Option(`${u.name} (${u.role === 'empty' ? '空账号' : '成员'})`, String(u.id)));
      const roleSel = el('select');
      roleSel.add(new Option('项目成员', 'member'));
      roleSel.add(new Option('项目组长', 'leader'));

      panel.append(
        el(
          'div',
          'banner-box',
          el('strong', { text: '🤝 邀请或添加成员加入本项目' }),
          el(
            'div',
            'toolbar',
            invSel,
            btn('📩 发送项目邀请（需对方确认接受）', async () => {
              const res = await act('invite_member', { id: proj.id, invitee_id: Number(invSel.value) });
              feedback(res.message);
            }, 'btn-sm accent'),
            roleSel,
            btn('直接拉入项目', async () => {
              const res = await act('add_project_member', { id: proj.id, user_id: Number(invSel.value), role: roleSel.value });
              feedback(res.message);
              await render();
            }, 'btn-sm'),
          ),
        ),
      );
    }

    if ((requests || []).length) {
      panel.append(el('h3', { text: `待审批入组申请 (${requests.filter((r) => r.status === 'pending').length})` }));
      for (const r of requests) {
        panel.append(
          el(
            'div',
            'team-row',
            el('div', '', el('strong', { text: r.applicant_name }), el('div', { className: 'muted', text: `${r.message} · 状态：${r.status}` })),
            r.status === 'pending'
              ? el(
                  'div',
                  'toolbar',
                  btn('通过入组', async () => { await act('review_join_request', { id: r.id, decision: 'approved' }); await render(); }, 'btn-sm accent'),
                  btn('拒绝', async () => { await act('review_join_request', { id: r.id, decision: 'rejected' }); await render(); }, 'btn-sm btn-danger'),
                )
              : null,
          ),
        );
      }
    }

    // Governance Switches
    const isAdmin = user.role === 'admin';
    const visCheck = el('input', { type: 'checkbox', checked: Boolean(proj.visible_to_empty), disabled: Boolean(proj.visible_to_empty_locked && !isAdmin) });
    const visLockCheck = el('input', { type: 'checkbox', checked: Boolean(proj.visible_to_empty_locked), hidden: !isAdmin });
    const aiCheck = el('input', { type: 'checkbox', checked: Boolean(proj.allow_member_ai), disabled: Boolean(proj.allow_member_ai_locked && !isAdmin) });
    const aiLockCheck = el('input', { type: 'checkbox', checked: Boolean(proj.allow_member_ai_locked), hidden: !isAdmin });
    const urgeCheck = el('input', { type: 'checkbox', checked: Boolean(proj.allow_member_urge) });
    const ruleSel = el('select');
    for (const [k, l] of [['workday', '工作日检测'], ['natural', '自然日检测'], ['custom', '自定义周几']]) ruleSel.add(new Option(l, k));
    ruleSel.value = proj.progress_rule_mode || 'workday';
    const cutoffIn = el('input', { type: 'time', value: proj.progress_cutoff_time || '18:00' });

    panel.append(
      el(
        'div',
        'banner-box',
        el('strong', { text: '⚙️ 项目协同规则与权限设置' }),
        el(
          'div',
          'form-grid',
          el('div', 'field', el('span', { text: '每日进度周期' }), ruleSel),
          el('div', 'field', el('span', { text: '截止打卡时间' }), cutoffIn),
        ),
        el('label', 'inline-check', visCheck, `对空账号开放可见（允许申请加入）${proj.visible_to_empty_locked ? ' 🔒已被管理员锁定' : ''}`),
        isAdmin ? el('label', 'inline-check', visLockCheck, '🔒 管理员锁定「对空账号可见」开关') : null,
        el('label', 'inline-check', aiCheck, `允许组员添加 AI 共享链接（需组长审批后可见）${proj.allow_member_ai_locked ? ' 🔒已被管理员锁定' : ''}`),
        isAdmin ? el('label', 'inline-check', aiLockCheck, '🔒 管理员锁定「组员 AI 权限」开关') : null,
        el('label', 'inline-check', urgeCheck, '允许组员互相催促进度'),
        btn('保存项目设置', async () => {
          const settings = {
            progress_rule_mode: ruleSel.value,
            progress_cutoff_time: cutoffIn.value,
            allow_member_urge: urgeCheck.checked,
            visible_to_empty: visCheck.checked,
            allow_member_ai: aiCheck.checked,
          };
          if (isAdmin) {
            settings.visible_to_empty_locked = visLockCheck.checked;
            settings.allow_member_ai_locked = aiLockCheck.checked;
          }
          const res = await act('update_project_settings', { id: proj.id, settings });
          feedback(res.message);
          await render();
        }, 'accent'),
      ),
    );

    if ((logs || []).length) {
      const logBox = el('details', 'banner-box', el('summary', { style: 'cursor:pointer;font-weight:600;', text: `📜 本项目设置变更审计日志 (${logs.length})` }));
      for (const l of logs.slice(0, 20)) {
        logBox.append(el('div', { className: 'muted', text: `${formatDate(l.created_at)} · ${l.summary_zh} (${l.old_value} → ${l.new_value})` }));
      }
      panel.append(logBox);
    }

    // Lifecycle Danger Zone
    const dangerBox = el('div', 'banner-box banner-warn', el('strong', { text: '⚠️ 项目生命周期终结区' }));
    const dangerBtns = el('div', 'toolbar');
    dangerBtns.append(
      btn('📦 结束项目并归档只读', async () => {
        if (!window.confirm(`高风险操作：确认要结束项目「${proj.name}」吗？\n\n结束后：\n1. 项目仓库转为全员只读归档，不可继续推送修改；\n2. 未参与其他进行中项目的成员（含组长）将自动重置为空账号；\n3. 历史文件、模型和对话记录将永久保留供查阅。`)) return;
        const res = await act('finish_project', { id: proj.id, confirmed: true });
        feedback(res.message);
        const me = await call('session');
        if (me.user) setAccount(me.user);
        await render();
      }, 'btn-danger'),
    );
    if (isAdmin) {
      dangerBtns.append(
        btn('🗑️ 管理员彻底删除项目（不进入归档）', async () => {
          if (!window.confirm(`不可逆破坏操作警告：确认直接彻底删除项目「${proj.name}」吗？\n\n注意：该项目将跳过归档直接物理销毁底层 Git 仓库、三维缓存与任务数据，不可找回！`)) return;
          const res = await act('admin_delete_project', { id: proj.id, confirmed: true });
          feedback(res.message);
          projectId = undefined;
          await render();
        }, 'btn-danger'),
      );
    }
    dangerBox.append(dangerBtns);
    panel.append(dangerBox);
    return panel;
  }

  async function renderPublicAiPage() {
    const { shares } = await act('public_ai_shares');
    const card = el('section', 'team-card', el('h2', { text: '🤖 授权开放查阅的 AI 技术对话分享' }));
    if (!shares?.length) {
      card.append(el('p', { className: 'muted', text: '暂无对外或对空账号开放的 AI 共享记录；项目内部专属 AI 对话请进入对应项目空间查看。' }));
      return card;
    }
    for (const s of shares) {
      card.append(
        el(
          'div',
          'team-row',
          el('div', '', el('div', 'toolbar', pill(s.platform, 'pill-info'), el('strong', { text: `[${s.project_name}] ${s.title}` })), el('div', { className: 'muted', text: `${s.source_label} · ${s.summary_text || ''}` })),
          btn('打开阅读气泡', () => void openAiShareModal(s.id, false), 'btn-sm accent'),
        ),
      );
    }
    return card;
  }

  async function renderNotificationsPage() {
    const data = await act('notifications');
    const panel = el('section', 'team-card');
    $('unread').textContent = data.unreadCount || '';
    panel.append(
      el(
        'div',
        'toolbar',
        el('h2', { text: '🔔 提醒与分级催促通知' }),
        btn('🖥️ 测试右下角通知弹窗', async () => {
          try {
            await invoke('test_desktop_notification');
            feedback('已在屏幕右下角弹出实时提醒窗口（支持一键点击直达对应项目/任务）。');
          } catch (err) {
            feedback(errText(err), true);
          }
        }, 'btn-sm'),
        data.unreadCount
          ? btn('全部标为已读', async () => {
              await act('read_notifications');
              await render();
            }, 'btn-sm')
          : null,
      ),
    );
    if (!data.items?.length) {
      panel.append(el('p', { className: 'muted', text: '暂无提醒或催促通知，当前协作节奏良好。' }));
      return panel;
    }
    for (const n of data.items) {
      const m = /^\/projects\/(\d+)/.exec(n.link_url || '');
      panel.append(
        el(
          'div',
          'team-row',
          el('div', '', el('div', 'toolbar', !n.is_read ? pill('未读', 'pill-danger') : pill('已读', 'pill-muted'), el('strong', { text: n.title })), el('div', { className: 'muted', text: `${n.body} · ${formatDate(n.created_at)}` })),
          el(
            'div',
            'toolbar',
            m ? btn('进入处理', () => {
              void act('mark_notification_read', { id: n.id }, true).then(() => {
                if (!n.is_read && user) $('unread').textContent = Math.max(0, Number($('unread').textContent) - 1) || '';
              }).catch(() => {});
              projectId = Number(m[1]);
              dirPath = '';
              view = n.link_url.includes('tab=progress') ? 'progress' : n.link_url.includes('tab=ai') ? 'ai' : n.link_url.includes('tab=settings') ? 'settings' : 'tasks';
              selectPage('projects');
            }, 'btn-sm accent') : null,
          ),
        ),
      );
    }
    return panel;
  }

  // ===== Event Bindings =====
  for (const tabBtn of document.querySelectorAll('[data-auth-tab]')) {
    tabBtn.onclick = () => switchAuthTab(tabBtn.dataset.authTab);
  }
  $('qr-refresh').onclick = () => void startQrSession();
  $('qr-copy-url').onclick = async () => {
    if (!qrScanUrl) return;
    try { await navigator.clipboard.writeText(qrScanUrl); $('qr-status').textContent = '✅ 已复制授权链接！请在手机浏览器或已登录客户端中打开。'; }
    catch { $('qr-status').textContent = '请手动选中上方链接复制。'; }
  };

  $('login-form').onsubmit = async (event) => {
    event.preventDefault();
    const submit = event.currentTarget.querySelector('[type=submit]');
    submit.disabled = true;
    try {
      const next = await call('login', {
        username: $('username').value.trim(),
        password: $('password').value,
        remember_me: $('remember-me').checked,
      });
      setAccount(next);
      invalidateTeamCache();
      $('account-dialog').close();
      if (next.must_change_password) openPasswordDialog(true);
      await render();
    } catch (error) {
      $('login-error').textContent = errText(error);
    } finally {
      $('password').value = '';
      submit.disabled = false;
    }
  };

  $('register-form').onsubmit = async (event) => {
    event.preventDefault();
    const submit = event.currentTarget.querySelector('[type=submit]');
    submit.disabled = true;
    try {
      const res = await call('register', {
        username: $('reg-username').value.trim(),
        name: $('reg-name').value.trim(),
        password: $('reg-password').value,
        invite_code: $('reg-invite').value.trim(),
        remember_me: $('reg-remember').checked,
      });
      setAccount(res.user);
      $('account-dialog').close();
      feedback(res.message || '账号注册成功！');
      await render();
    } catch (error) {
      $('register-error').textContent = errText(error);
    } finally {
      $('reg-password').value = '';
      submit.disabled = false;
    }
  };

  $('password-form').onsubmit = async (event) => {
    event.preventDefault();
    const submit = event.currentTarget.querySelector('[type=submit]');
    submit.disabled = true;
    try {
      await call('change_password', {
        current_password: $('current-password-wrap').hidden ? null : $('current-password').value,
        password: $('new-password').value,
      });
      user.must_change_password = false;
      setAccount(user);
      $('password-dialog').close();
      await render();
    } catch (error) {
      $('password-error').textContent = errText(error);
    } finally {
      submit.disabled = false;
      $('new-password').value = '';
      $('current-password').value = '';
    }
  };

  $('new-project-btn').onclick = openCreateProjectDialog;
  $('create-project-form').onsubmit = async (event) => {
    event.preventDefault();
    if (creatingProject) return;
    const form = event.currentTarget;
    const submit = form.querySelector('[type=submit]');
    const cancelBtn = form.querySelector('[data-close="create-project-dialog"]');
    const origLabel = submit.textContent;
    if (!createProjectRequestId) {
      createProjectRequestId = typeof crypto?.randomUUID === 'function'
        ? crypto.randomUUID()
        : `desk_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 10)}`;
    }
    creatingProject = true;
    submit.disabled = true;
    submit.textContent = '正在创建项目…';
    if (cancelBtn) cancelBtn.disabled = true;
    $('cp-error').textContent = '';
    try {
      const res = await act('create_project', {
        name: $('cp-name').value.trim(),
        description: $('cp-desc').value.trim(),
        progress_rule_mode: $('cp-rule').value,
        progress_cutoff_time: $('cp-cutoff').value,
        visible_to_empty: $('cp-visible-empty').checked,
        client_request_id: createProjectRequestId,
      });
      if (res.updatedRole && user) {
        user.role = res.updatedRole;
        setAccount(user);
      }
      createProjectRequestId = '';
      projectId = res.projectId;
      view = 'tasks';
      $('create-project-dialog').close();
      $('cp-name').value = '';
      $('cp-desc').value = '';
      feedback(res.message);
      await render();
    } catch (error) {
      $('cp-error').textContent = errText(error);
    } finally {
      creatingProject = false;
      submit.disabled = false;
      submit.textContent = origLabel;
      if (cancelBtn) cancelBtn.disabled = false;
    }
  };

  $('account-button').onclick = async () => {
    if (!user) return openAuthDialog('login');
    if (!window.confirm(`确认退出「${user.name}」的当前桌面登录会话吗？`)) return;
    try { await call('logout'); } catch {}
    setAccount(undefined);
    selectPage('projects');
  };

  $('team-refresh').onclick = () => {
    invalidateTeamCache();
    void render();
  };

  function navigateFromLinkUrl(linkUrl) {
    const raw = String(linkUrl || '/');
    const m = /\/projects\/(\d+)/.exec(raw);
    if (m) {
      projectId = Number(m[1]);
      dirPath = '';
      view = raw.includes('tab=progress')
        ? 'progress'
        : raw.includes('tab=files')
          ? 'files'
          : raw.includes('tab=ai')
            ? 'ai'
            : raw.includes('tab=settings')
              ? 'settings'
              : 'tasks';
      selectPage('projects');
      return;
    }
    if (raw.includes('notifications')) {
      selectPage('notifications');
      return;
    }
    if (raw.includes('/tasks')) {
      selectPage('tasks');
      return;
    }
    selectPage('projects');
  }

  window.__setDesktopUnread = (count) => {
    if (!user || user.must_change_password) return;
    if (Number($('unread').textContent) !== count) reads.delete(readKey('notifications', {}));
    $('unread').textContent = count || '';
  };

  window.__onDesktopNotif = (fromLiveStream) => {
    if (!user || user.must_change_password) return;
    reads.delete(readKey('notifications', {}));
    if (fromLiveStream) $('unread').textContent = Number($('unread').textContent) + 1;
    if (page !== 'notifications') return;
    clearTimeout(notificationRefresh);
    notificationRefresh = setTimeout(() => {
      if (page === 'notifications' && user) void render();
    }, 300);
  };

  window.__consumeNotifNav = async () => {
    try {
      const link = await invoke('consume_notification_nav');
      if (link) navigateFromLinkUrl(link);
    } catch {}
  };

  function applySession(sess) {
    swAvailable = Boolean(sess.swAvailable);
    onSessionReady?.(sess);
    setAccount(sess.authenticated ? sess.user : undefined);
    if (user?.must_change_password && !$('password-dialog').open) openPasswordDialog(true);
  }

  // Show the remembered workspace while the server checks the session.
  (async () => {
    const startupAccount = accountGeneration;
    try {
      const local = await call('session', { local_only: true });
      if (startupAccount !== accountGeneration) return;
      applySession(local);
      const account = accountGeneration;
      void render();
      void window.__consumeNotifNav();
      if (local.checking) {
        const sess = await call('session');
        if (account !== accountGeneration || sess.superseded) return;
        applySession(sess);
        if (account !== accountGeneration) await render();
        if (sess.expired && page !== 'git') feedback('您之前的登录会话已过期或在其他端退出，请重新登录。');
      }
    } catch {
      if (startupAccount === accountGeneration) void render();
    }
  })();

  return {
    open(next) {
      page = next;
      void render();
    },
    async linkCommit(remote, sha) {
      const match = /\/api\/git\/(\d+)\.git$/.exec(remote || '');
      if (!match) return;
      const { tasks } = await call('tasks', { id: Number(match[1]) });
      await choice(
        '将此次本地推送提交关联到设计任务',
        (tasks || []).map((t) => [String(t.id), `#${t.issue_index || t.id} ${t.title}`]),
        async (value) => (await call('link_commit', { id: Number(value), sha })).message,
      );
    },
  };
}
