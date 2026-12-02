import { el, btn, pill, formatBytes, errText, renderMarkdownDom } from './renderers.js';

const { invoke } = window.__TAURI__.core;
const call = (action, args = {}) => invoke('collaborate', { request: { action, ...args } });

export function setupDevTools() {
  const dlg = document.getElementById('dev-dialog');
  const openBtn = document.getElementById('dev-mode-btn');
  const body = document.getElementById('dev-body');
  if (!dlg || !openBtn || !body) return;

  let activeTab = 'logs'; // 'logs' | 'diag' | 'agent' | 'api'
  let pollTimer = null;
  let lastCreatedToken = '';
  let cachedDiagnostics = null;
  let filterLevel = '';
  let filterCat = '';
  let searchKw = '';

  async function syncBadge() {
    try {
      const st = await invoke('get_dev_mode_state');
      openBtn.classList.toggle('dev-on', Boolean(st?.enabled));
      openBtn.textContent = st?.enabled ? '🛠️ 开发者模式 · 开启' : '🛠️ 开发者模式';
      return st;
    } catch {
      return null;
    }
  }

  function stopPolling() {
    if (pollTimer) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  async function renderLogsTab() {
    const [st, logsRes] = await Promise.all([
      invoke('get_dev_mode_state'),
      invoke('get_dev_logs', {
        level: filterLevel || null,
        category: filterCat || null,
        limit: 400,
      }),
    ]);

    const wrap = el('div', 'dev-section');
    const toggleInput = el('input', { type: 'checkbox', checked: Boolean(st?.enabled) });
    toggleInput.onchange = async () => {
      await invoke('set_dev_mode', { enabled: toggleInput.checked });
      await syncBadge();
      await drawTab();
    };

    const topCtrl = el(
      'div',
      'banner-box',
      el(
        'div',
        'toolbar',
        el('label', 'inline-check', toggleInput, el('strong', { text: '开启开发者详细日志落盘模式（记录全量 API 耗时、Git 指纹与 SolidWorks COM 详情）' })),
        pill(st?.enabled ? '详细采集开启' : '仅记录错误与关键事件', st?.enabled ? 'pill-ok' : 'pill-muted'),
      ),
      el('div', {
        className: 'muted',
        text: `本地日志文件：${st?.logFile || '-'}（当前 ${formatBytes(st?.logSizeBytes || 0)} · 内存缓冲 ${st?.entryCount || 0} 条，超 5MB 自动轮转）`,
      }),
    );

    const lvlSel = el('select');
    for (const [v, t] of [['', '全部级别'], ['INFO', 'INFO'], ['WARN', 'WARN'], ['ERROR', 'ERROR']]) {
      lvlSel.add(new Option(t, v));
    }
    lvlSel.value = filterLevel;
    lvlSel.onchange = () => { filterLevel = lvlSel.value; void drawTab(); };

    const catSel = el('select');
    for (const [v, t] of [
      ['', '全部分类'],
      ['sw_preview', 'SolidWorks 预览'],
      ['api', '服务端 API'],
      ['git', '本地 Git 同步'],
      ['diagnostics', '环境诊断'],
      ['ui', '前端界面'],
      ['system', '系统运行'],
    ]) {
      catSel.add(new Option(t, v));
    }
    catSel.value = filterCat;
    catSel.onchange = () => { filterCat = catSel.value; void drawTab(); };

    const kwIn = el('input', { type: 'search', value: searchKw, placeholder: '关键词过滤…' });
    kwIn.oninput = () => { searchKw = kwIn.value.trim().toLowerCase(); drawRowsOnly(); };

    const bar = el(
      'div',
      'toolbar',
      lvlSel,
      catSel,
      kwIn,
      btn('🔄 刷新日志', () => void drawTab(), 'btn-sm'),
      btn('📂 打开日志目录', async () => { await invoke('open_dev_log_dir'); }, 'btn-sm'),
      btn('💾 导出 .log 文件', async () => {
        const saved = await invoke('export_dev_logs');
        if (saved) window.alert(`日志已导出至：${saved}`);
      }, 'btn-sm accent'),
      btn('🗑️ 清空', async () => {
        await invoke('clear_dev_logs');
        await drawTab();
      }, 'btn-sm btn-danger'),
    );

    const logListEl = el('div', 'dev-log-list');
    const allEntries = (logsRes?.entries || []).slice().reverse();

    function drawRowsOnly() {
      logListEl.replaceChildren();
      const matched = searchKw
        ? allEntries.filter(
            (e) =>
              (e.title || '').toLowerCase().includes(searchKw) ||
              (e.detail || '').toLowerCase().includes(searchKw) ||
              (e.category || '').toLowerCase().includes(searchKw),
          )
        : allEntries;

      if (!matched.length) {
        logListEl.append(el('p', { className: 'muted', style: 'padding:12px;', text: '当前筛选下暂无日志记录。' }));
        return;
      }
      for (const e of matched.slice(0, 200)) {
        const cls = e.level === 'ERROR' ? 'pill-danger' : e.level === 'WARN' ? 'pill-warn' : 'pill-info';
        const row = el(
          'div',
          'dev-log-row',
          el(
            'div',
            'toolbar',
            el('span', { className: 'muted mono', text: `#${e.seq} ${String(e.ts).slice(11, 23)}` }),
            pill(e.level, cls),
            pill(e.category, 'pill-muted'),
            e.durationMs !== null && e.durationMs !== undefined ? pill(`${e.durationMs}ms`, 'pill-muted') : null,
            el('strong', { text: e.title }),
          ),
          e.detail ? el('pre', { className: 'dev-log-detail', text: e.detail }) : null,
        );
        logListEl.append(row);
      }
    }
    drawRowsOnly();

    wrap.append(topCtrl, bar, logListEl);
    return wrap;
  }

  async function renderDiagnosticsTab() {
    if (!cachedDiagnostics) {
      cachedDiagnostics = await invoke('run_dev_diagnostics', { probeSwCom: false, clearRepoCaches: false });
    }
    const d = cachedDiagnostics;
    const wrap = el('div', 'dev-section');

    const ctrl = el(
      'div',
      'toolbar',
      btn('🔍 刷新系统与网络自检', async () => {
        cachedDiagnostics = await invoke('run_dev_diagnostics', {
          probeSwCom: false, clearRepoCaches: false, probeNetwork: true,
        });
        await drawTab();
      }, 'accent'),
      btn('🧊 实测本机 SolidWorks COM 握手 (Open/Revision)', async () => {
        cachedDiagnostics = await invoke('run_dev_diagnostics', { probeSwCom: true, clearRepoCaches: false });
        await drawTab();
      }),
      btn('🧹 清空本地 Git 指纹与 HEAD 缓存', async () => {
        cachedDiagnostics = await invoke('run_dev_diagnostics', { probeSwCom: false, clearRepoCaches: true });
        await drawTab();
      }),
    );

    const grid = el(
      'div',
      'grid-2',
      el(
        'div',
        'stat-box',
        el('strong', { text: '客户端与服务器连通性' }),
        el('div', { className: 'muted', text: `版本：v${d.clientVersion} (${d.os}/${d.arch})` }),
        el('div', { className: 'muted', text: `服务网关：${d.serverOrigin}` }),
        el('div', {
          className: 'muted',
          text: d.serverCheck?.ok
            ? `${d.serverCheck.protocol} · 响应头 ${d.serverCheck.headerMs} ms · 接收完成 ${d.serverCheck.latencyMs} ms`
            : `连接异常：${d.serverCheck?.error || d.serverCheck?.status}`,
        }),
        el('div', { className: 'muted', text: d.authenticated ? `登录状态：${d.userName} (${d.userRole})` : '登录状态：未登录' }),
      ),
      el(
        'div',
        'stat-box',
        el('strong', { text: '本机工程工具链' }),
        el('div', { className: 'muted', text: `Git：${d.gitVersion}` }),
        el('div', { className: 'muted', text: `Git LFS：${d.gitLfsVersion}` }),
        el('div', { className: 'muted', text: `SolidWorks 注册表检测：${d.swInstalled ? '✅ 已安装' : '⚠️ 未检测到'}` }),
        el('div', { className: 'muted', text: `已绑定本地项目数：${Object.keys(d.repoBindings || {}).length}` }),
      ),
    );

    wrap.append(ctrl, grid);

    if (d.networkComparison) {
      const stages = { connect: '建立连接', headers: '读取响应头', body: '读取响应体' };
      for (const [label, result] of [
        ['主连接', d.networkComparison.http1],
        ['备用连接', d.networkComparison.negotiated],
      ]) {
        const box = el('div', 'stat-box', el('strong', { text: label }));
        for (const [name, sample] of [['更新清单', result.manifest], ['增量包测速', result.downloadSample]]) {
          if (!sample) continue;
          const detail = sample.ok
            ? `${sample.protocol} · ${sample.headerMs} ms 收到响应头 · ${formatBytes(sample.bytes)} / ${sample.latencyMs} ms`
            : `${stages[sample.stage] || '解析响应'}失败 · ${sample.error || '响应无效'} · ${sample.latencyMs} ms`;
          box.append(el('div', { className: 'muted', text: `${name} · ${detail}` }));
          if (sample.ok && Number.isFinite(sample.bodyMbps) && Number.isFinite(sample.endToEndMbps)) {
            box.append(el('div', {
              className: 'muted',
              text: `响应体 ${sample.bodyMbps.toFixed(1)} Mbps · 端到端 ${sample.endToEndMbps.toFixed(1)} Mbps`,
            }));
          }
          if (sample.trace || sample.cache) {
            box.append(el('div', { className: 'muted mono', text: [sample.trace, sample.cache].filter(Boolean).join(' · ') }));
          }
        }
        wrap.append(box);
      }
    }

    if (d.swProbe) {
      const ok = Boolean(d.swProbe.ok);
      wrap.append(
        el(
          'div',
          `banner-box ${ok ? 'banner-ok' : 'banner-warn'}`,
          el('strong', { text: ok ? `✅ SolidWorks COM 握手成功（版本号：${d.swProbe.revision || '未知'}）` : '⚠️ SolidWorks COM 握手异常' }),
          el('pre', { className: 'dev-log-detail', text: JSON.stringify(d.swProbe, null, 2) }),
        ),
      );
    }

    if (d.repoBindings && Object.keys(d.repoBindings).length) {
      wrap.append(
        el(
          'div',
          'banner-box',
          el('strong', { text: '已持久化的项目与本地仓库目录映射' }),
          el('pre', { className: 'dev-log-detail', text: JSON.stringify(d.repoBindings, null, 2) }),
        ),
      );
    }

    return wrap;
  }

  async function renderAgentTab() {
    const wrap = el('div', 'dev-section');
    const [tokRes, docsRes] = await Promise.all([
      call('api_tokens').catch((e) => ({ error: errText(e), tokens: [] })),
      call('agent_docs').catch(() => ({ markdown: '' })),
    ]);

    const tokNameIn = el('input', { placeholder: '令牌用途名称（例如：机械设计 Agent 自动派单）' });
    const daysSel = el('select');
    daysSel.add(new Option('永久有效', '0'));
    daysSel.add(new Option('90 天有效期', '90'));
    daysSel.add(new Option('365 天有效期', '365'));

    const tokenCard = el(
      'div',
      'banner-box',
      el('strong', { text: '🔑 机械类 AI Agent 永久 API 访问令牌 (mtgit_pat_...)' }),
      el('p', { className: 'muted', text: '外部 Agent 可携带 Authorization: Bearer mtgit_pat_... 或 X-API-Key 请求底层接口，且不受浏览器退出影响。' }),
      el(
        'div',
        'toolbar',
        tokNameIn,
        daysSel,
        btn('➕ 生成新 Agent API Token', async () => {
          const days = Number(daysSel.value) || null;
          const res = await call('create_api_token', { name: tokNameIn.value.trim() || null, expires_in_days: days });
          lastCreatedToken = res.token || '';
          await drawTab();
        }, 'accent'),
      ),
    );

    if (lastCreatedToken) {
      tokenCard.append(
        el(
          'div',
          'banner-box banner-ok',
          el('strong', { text: '✅ 新令牌已生成（关闭或切换后不再显示明文，请立即复制保存）：' }),
          el('code', { className: 'inline-code', text: lastCreatedToken }),
          btn('📋 一键复制令牌', async () => {
            await navigator.clipboard.writeText(lastCreatedToken);
            window.alert('已复制 Agent API Token 到剪贴板！');
          }, 'btn-sm accent'),
        ),
      );
    }

    if (tokRes.error) {
      tokenCard.append(el('p', { className: 'muted', text: `请先登录 MTGit 账号后生成管理令牌：${tokRes.error}` }));
    } else {
      for (const t of tokRes.tokens || []) {
        tokenCard.append(
          el(
            'div',
            'team-row',
            el('div', '', el('strong', { text: t.name }), el('span', { className: 'muted', text: ` · ${t.token_prefix}... · 创建于 ${t.created_at}${t.last_used_at ? ` · 最近调用 ${t.last_used_at}` : ''}` })),
            btn('吊销失效', async () => {
              if (!window.confirm(`确认吊销令牌「${t.name}」吗？`)) return;
              await call('delete_api_token', { id: t.id });
              await drawTab();
            }, 'btn-sm btn-danger'),
          ),
        );
      }
    }
    wrap.append(tokenCard);

    if (docsRes?.markdown) {
      const docCard = el(
        'div',
        'team-card',
        el(
          'div',
          'toolbar',
          el('strong', { text: '📘 底层接口文档（可直接复制发送给机械类 Agent 自动分配任务）' }),
          btn('📋 复制完整 Markdown 接口文档', async () => {
            await navigator.clipboard.writeText(docsRes.markdown);
            window.alert('已复制完整的 MTGit Agent API 接口文档（Markdown）！');
          }, 'btn-sm accent'),
        ),
        renderMarkdownDom(docsRes.markdown),
      );
      wrap.append(docCard);
    } else {
      wrap.append(el('p', { className: 'muted', text: '登录后即可在此查看并一键复制《底层接口与机械 Agent 自动调度规范》。' }));
    }

    return wrap;
  }

  function renderApiTesterTab() {
    const wrap = el('div', 'dev-section');
    const methodSel = el('select');
    for (const m of ['GET', 'POST', 'PUT', 'PATCH', 'DELETE']) methodSel.add(new Option(m, m));
    const pathIn = el('input', { value: '/api/agent/projects/21/context', placeholder: '/api/...' });
    const bodyIn = el('textarea', { rows: 5, placeholder: '可选 JSON 请求体，例如 {"tasks":[{"title":"凸轮轮廓计算与绘制","requiredSpecialty":"cam"}]}' });
    const resultPre = el('pre', { className: 'dev-log-detail', text: '在此查看接口响应 JSON（自动携带当前登录会话身份）…' });

    const quickExamples = [
      ['获取项目全景上下文', 'GET', '/api/agent/projects/21/context', ''],
      ['OpenAPI 规范', 'GET', '/api/agent/openapi.json', ''],
      ['查看待转换 SW 模型', 'GET', '/api/projects/21/pending-sld-jobs', ''],
      ['推荐任务负责人', 'POST', '/api/projects/21/tasks/recommend-assignee', '{"title":"设计主凸轮分度机构","requiredSpecialty":"cam"}'],
    ];

    const presetBar = el('div', 'toolbar');
    for (const [label, m, p, b] of quickExamples) {
      presetBar.append(
        btn(label, () => {
          methodSel.value = m;
          pathIn.value = p;
          bodyIn.value = b;
        }, 'btn-sm'),
      );
    }

    wrap.append(
      el(
        'div',
        'banner-box',
        el('strong', { text: '🧪 底层 REST API 调试台' }),
        presetBar,
        el(
          'div',
          'toolbar',
          methodSel,
          pathIn,
          btn('▶ 发送请求', async () => {
            const t0 = performance.now();
            try {
              const parsedBody = bodyIn.value.trim() ? JSON.parse(bodyIn.value.trim()) : null;
              const res = await call('dev_api_call', {
                method: methodSel.value,
                path: pathIn.value.trim(),
                body: parsedBody,
              });
              const ms = Math.round(performance.now() - t0);
              resultPre.textContent = `// HTTP 200 OK (${ms} ms)\n${JSON.stringify(res, null, 2)}`;
            } catch (err) {
              resultPre.textContent = `// ERROR: ${errText(err)}`;
            }
          }, 'accent'),
        ),
        bodyIn,
        resultPre,
      ),
    );
    return wrap;
  }

  let renderVersion = 0;
  async function drawTab() {
    const version = ++renderVersion;
    for (const b of dlg.querySelectorAll('[data-dev-tab]')) {
      b.setAttribute('aria-pressed', String(b.dataset.devTab === activeTab));
    }
    try {
      let node;
      if (activeTab === 'logs') node = await renderLogsTab();
      else if (activeTab === 'diag') node = await renderDiagnosticsTab();
      else if (activeTab === 'agent') node = await renderAgentTab();
      else node = renderApiTesterTab();
      if (version === renderVersion && dlg.open) body.replaceChildren(node);
    } catch (error) {
      if (version === renderVersion && dlg.open) body.replaceChildren(el('p', { className: 'form-error', text: errText(error) }));
    }
  }

  for (const tb of dlg.querySelectorAll('[data-dev-tab]')) {
    tb.onclick = () => {
      activeTab = tb.dataset.devTab;
      void drawTab();
    };
  }

  function openDevDialog(defaultTab = 'logs') {
    activeTab = defaultTab;
    cachedDiagnostics = null;
    if (!dlg.open) dlg.showModal();
    void drawTab();
    stopPolling();
    pollTimer = setInterval(() => {
      if (dlg.open && activeTab === 'logs' && !searchKw) {
        void drawTab();
      }
    }, 3500);
  }

  dlg.addEventListener('close', () => {
    renderVersion++;
    stopPolling();
  });

  return openDevDialog;
}
