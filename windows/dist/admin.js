import {
  el,
  btn,
  pill,
  roleBadge,
  formatBytes,
  formatDate,
  errText,
} from './renderers.js';

export function createAdminModule({ act, feedback, openProjectById, render }) {
  let activeSubTab = 'users'; // 'users' | 'projects' | 'invites' | 'approvals' | 'system'
  const selectedUsers = new Set();
  const selectedProjects = new Set();
  let lastBatchMsg = null;
  let editingUser = null;

  function openUserEditModal(u, focusPassword = false) {
    editingUser = u;
    document.getElementById('ue-title').textContent = focusPassword
      ? `重置「${u.name}」的登录密码与账号配置`
      : `编辑「${u.name}」账号资料与权限`;
    document.getElementById('ue-name').value = u.name || '';
    document.getElementById('ue-username').value = '';
    document.getElementById('ue-role').value = u.role || 'member';
    document.getElementById('ue-active').checked = Boolean(u.is_active);
    document.getElementById('ue-password').value = '';
    document.getElementById('ue-force-pw').checked = true;
    document.getElementById('ue-error').textContent = '';
    document.getElementById('user-edit-dialog').showModal();
    if (focusPassword) document.getElementById('ue-password').focus();
  }

  document.getElementById('user-edit-form').onsubmit = async (ev) => {
    ev.preventDefault();
    if (!editingUser) return;
    const errEl = document.getElementById('ue-error');
    errEl.textContent = '';
    const nextName = document.getElementById('ue-name').value.trim();
    const nextUsername = document.getElementById('ue-username').value.trim();
    const nextRole = document.getElementById('ue-role').value;
    const nextActive = document.getElementById('ue-active').checked;
    const nextPw = document.getElementById('ue-password').value;
    const forcePw = document.getElementById('ue-force-pw').checked;
    if (nextPw && nextPw.length < 6) {
      errEl.textContent = '新密码长度不能少于 6 位。';
      return;
    }
    const submitBtn = ev.currentTarget.querySelector('[type=submit]');
    submitBtn.disabled = true;
    try {
      const msgs = [];
      const uRes = await act('admin_update_user', {
        id: editingUser.id,
        name: nextName || null,
        new_username: nextUsername || null,
        role: nextRole,
        is_active: nextActive,
      });
      if (uRes?.message) msgs.push(uRes.message);
      if (nextPw) {
        const pRes = await act('admin_reset_user_password', {
          id: editingUser.id,
          password: nextPw,
          force_change: forcePw,
        });
        if (pRes?.message) msgs.push(pRes.message);
      }
      lastBatchMsg = { message: msgs.join(' · ') || '账号设置已更新。' };
      document.getElementById('user-edit-dialog').close();
      await render();
    } catch (error) {
      errEl.textContent = errText(error);
    } finally {
      submitBtn.disabled = false;
    }
  };

  async function renderAdminCenter() {
    const root = el('div', 'team-card');
    const subNav = el('div', 'toolbar tabbar');
    for (const [k, lbl] of [
      ['users', '👥 账号与批量治理'],
      ['projects', '📁 项目空间与批量管理'],
      ['invites', '🎟️ 注册邀请码'],
      ['approvals', '🛡️ 全局审批与审计日志'],
      ['system', '💾 存储与上传策略'],
    ]) {
      const b = btn(lbl, () => {
        activeSubTab = k;
        lastBatchMsg = null;
        void render();
      });
      b.setAttribute('aria-pressed', String(activeSubTab === k));
      subNav.append(b);
    }
    root.append(subNav);

    if (lastBatchMsg) {
      root.append(
        el(
          'div',
          'banner-box banner-ok',
          el('strong', { text: lastBatchMsg.message }),
          lastBatchMsg.details
            ? el('span', { className: 'muted', text: lastBatchMsg.details })
            : null,
        ),
      );
    }

    if (activeSubTab === 'users') await renderUsersTab(root);
    else if (activeSubTab === 'projects') await renderProjectsTab(root);
    else if (activeSubTab === 'invites') await renderInvitesTab(root);
    else if (activeSubTab === 'approvals') await renderApprovalsTab(root);
    else await renderSystemTab(root);

    return root;
  }

  async function renderUsersTab(root) {
    const [{ users }, { projects }] = await Promise.all([act('admin_users'), act('admin_projects')]);
    const activeProjects = (projects || []).filter((p) => p.status === 'active');

    // 1. Create single user form (admins can create admin/leader/member/empty accounts)
    const createBox = el('details', 'banner-box');
    const cSummary = el('summary', { style: 'cursor:pointer;font-weight:700;', text: '➕ 创建单个账号（支持设置管理员 / 组长 / 成员 / 空账号）' });
    const cUsername = el('input', { placeholder: '登录账号名（如 zhang_eng）' });
    const cName = el('input', { placeholder: '真实姓名（如 张工）' });
    const cPassword = el('input', { type: 'password', placeholder: '初始密码（至少6位）' });
    const cRole = el('select');
    for (const [v, l] of [['member', '项目成员'], ['leader', '组长'], ['empty', '空账号'], ['admin', '系统管理员']]) {
      cRole.add(new Option(l, v));
    }
    const cMust = el('input', { type: 'checkbox', checked: true });
    const cSubmit = btn('创建账号', async () => {
      try {
        const res = await act('admin_create_user', {
          username: cUsername.value.trim(),
          name: cName.value.trim(),
          password: cPassword.value,
          role: cRole.value,
          must_change_password: cMust.checked,
        });
        lastBatchMsg = { message: res.message };
        await render();
      } catch {}
    }, 'accent');
    createBox.append(
      cSummary,
      el(
        'div',
        'form-grid',
        el('div', 'field', el('span', { text: '登录账号名' }), cUsername),
        el('div', 'field', el('span', { text: '真实姓名' }), cName),
        el('div', 'field', el('span', { text: '初始密码' }), cPassword),
        el('div', 'field', el('span', { text: '系统身份' }), cRole),
        el('label', 'inline-check', cMust, '首次登录需改密'),
        cSubmit,
      ),
    );
    root.append(createBox);

    // 2. Batch import form
    const batchImportBox = el('details', 'banner-box');
    const bSummary = el('summary', { style: 'cursor:pointer;font-weight:700;', text: '📥 批量导入创建多个账号（每行：姓名,登录账号,密码,身份）' });
    const bText = el('textarea', {
      rows: 4,
      placeholder: '每行一条，逗号分隔（密码和身份可省略使用默认值）：\n王工,wang_cad,InitPass123,member\n李工,li_struct,,empty',
    });
    const bDefPass = el('input', { type: 'password', placeholder: '默认初始密码（留空则每行必须填）' });
    const bDefRole = el('select');
    for (const [v, l] of [['empty', '默认：空账号'], ['member', '默认：项目成员'], ['leader', '默认：组长'], ['admin', '默认：管理员']]) {
      bDefRole.add(new Option(l, v));
    }
    const bSubmit = btn('开始批量导入', async () => {
      const lines = bText.value.split(/\r?\n/);
      const items = [];
      lines.forEach((raw, idx) => {
        const line = raw.trim();
        if (!line) return;
        const parts = line.split(/[,，\t]+/).map((s) => s.trim());
        items.push({
          sourceLine: idx + 1,
          name: parts[0] || '',
          username: parts[1] || '',
          password: parts[2] || '',
          role: parts[3] || '',
        });
      });
      if (!items.length) return feedback('请输入待导入的成员清单。', true);
      try {
        const res = await act('admin_batch_create_users', {
          items,
          default_password: bDefPass.value || null,
          default_role: bDefRole.value,
          must_change_password: true,
        });
        const failTxt = (res.failedItems || [])
          .map((f) => `第 ${f.line} 行 (${f.input})：${f.reason}`)
          .join('；');
        lastBatchMsg = { message: res.message, details: failTxt };
        await render();
      } catch {}
    }, 'accent');
    batchImportBox.append(
      bSummary,
      bText,
      el(
        'div',
        'form-grid',
        el('div', 'field', el('span', { text: '默认密码（可选）' }), bDefPass),
        el('div', 'field', el('span', { text: '默认身份' }), bDefRole),
        bSubmit,
      ),
    );
    root.append(batchImportBox);

    // 3. Search + filter + cross-filter multi-select + batch operations
    const qInput = el('input', { type: 'search', placeholder: '按真实姓名筛选账号…' });
    const roleFilter = el('select');
    for (const [v, l] of [['', '全部身份'], ['admin', '系统管理员'], ['leader', '组长'], ['member', '项目成员'], ['empty', '空账号']]) {
      roleFilter.add(new Option(l, v));
    }
    const statusFilter = el('select');
    for (const [v, l] of [['', '全部状态'], ['1', '仅已启用'], ['0', '仅已停用']]) {
      statusFilter.add(new Option(l, v));
    }

    const listEl = el('div', 'admin-check-list');
    const selectedLabel = el('span', 'pill pill-info');

    const getFiltered = () =>
      (users || []).filter((u) => {
        if (qInput.value.trim() && !String(u.name || '').toLowerCase().includes(qInput.value.trim().toLowerCase())) return false;
        if (roleFilter.value && u.role !== roleFilter.value) return false;
        if (statusFilter.value && String(u.is_active) !== statusFilter.value) return false;
        return true;
      });

    const batchOp = el('select');
    for (const [v, l] of [
      ['activate', '批量启用账号'],
      ['deactivate', '批量停用账号'],
      ['set_role:member', '批量设为：项目成员'],
      ['set_role:leader', '批量设为：组长'],
      ['set_role:empty', '批量设为：空账号'],
      ['set_role:admin', '批量设为：系统管理员'],
      ['reset_password', '批量重置密码'],
      ['assign_project:member', '批量加入项目（作为成员）'],
      ['assign_project:leader', '批量加入项目（作为组长）'],
      ['remove_from_project', '批量移出项目'],
      ['delete', '批量永久删除账号'],
    ]) {
      batchOp.add(new Option(l, v));
    }

    const batchPwInput = el('input', { type: 'password', placeholder: '统一新密码（至少6位）', hidden: true });
    const targetProjectsBox = el('div', { className: 'banner-box', hidden: true });
    const chosenProjIds = new Set();
    targetProjectsBox.replaceChildren(el('strong', { text: '选择目标进行中项目：' }));
    const projChecks = el('div', 'toolbar');
    for (const p of activeProjects) {
      const cb = el('input', { type: 'checkbox' });
      cb.onchange = () => {
        if (cb.checked) chosenProjIds.add(p.id);
        else chosenProjIds.delete(p.id);
      };
      projChecks.append(el('label', 'inline-check', cb, p.name));
    }
    targetProjectsBox.append(projChecks);

    batchOp.onchange = () => {
      batchPwInput.hidden = batchOp.value !== 'reset_password';
      targetProjectsBox.hidden = !/^(assign_project|remove_from_project)/.test(batchOp.value);
    };

    const execBatchBtn = btn('执行批量账号操作', async () => {
      if (!selectedUsers.size) return;
      const [op, mod] = batchOp.value.split(':');
      const dangerous = ['delete', 'deactivate'].includes(op);
      if (dangerous && !window.confirm(`确认对已勾选的 ${selectedUsers.size} 个账号执行「${batchOp.selectedOptions[0].label}」吗？`)) {
        return;
      }
      if (op === 'reset_password' && batchPwInput.value.length < 6) {
        return feedback('请输入至少 6 位的统一新密码。', true);
      }
      if (/^(assign_project|remove_from_project)$/.test(op) && !chosenProjIds.size) {
        return feedback('请至少勾选一个目标项目。', true);
      }
      try {
        const res = await act('batch_users', {
          ids: [...selectedUsers],
          operation: op,
          role: mod || null,
          password: op === 'reset_password' ? batchPwInput.value : null,
          force_change: true,
          projects: targetProjectsBox.hidden ? null : [...chosenProjIds],
          confirmed: true,
        });
        lastBatchMsg = {
          message: res.message,
          details: [...(res.skipped || []), ...(res.errors || [])].join('；'),
        };
        selectedUsers.clear();
        await render();
      } catch {}
    }, 'accent');

    function redrawUsers() {
      listEl.replaceChildren();
      selectedLabel.textContent = `已跨越筛选保留选中 ${selectedUsers.size} 人`;
      execBatchBtn.disabled = selectedUsers.size === 0;
      const filtered = getFiltered();
      if (!filtered.length) {
        listEl.append(el('p', { className: 'muted', text: '无匹配账号记录。' }));
        return;
      }
      for (const u of filtered) {
        const cb = el('input', { type: 'checkbox', checked: selectedUsers.has(u.id) });
        cb.onchange = () => {
          if (cb.checked) selectedUsers.add(u.id);
          else selectedUsers.delete(u.id);
          selectedLabel.textContent = `已跨越筛选保留选中 ${selectedUsers.size} 人`;
          execBatchBtn.disabled = selectedUsers.size === 0;
        };
        const projText = (u.projects || []).map((p) => `${p.projectName}(${p.projectRole === 'leader' ? '组长' : '成员'})`).join('、') || '暂未归属进行中项目';
        const left = el(
          'label',
          'inline-check',
          cb,
          el(
            'div',
            '',
            el('div', 'toolbar', el('strong', { text: u.name }), roleBadge(u.role), u.is_active ? pill('正常', 'pill-ok') : pill('已停用', 'pill-danger')),
            el('div', { className: 'muted', text: `ID #${u.id} · ${projText}` }),
          ),
        );
        const actions = el(
          'div',
          'toolbar',
          btn('改名 / 设身份 / 启停', () => openUserEditModal(u, false), 'btn-sm'),
          btn('重置密码', () => openUserEditModal(u, true), 'btn-sm'),
          btn('删除', async () => {
            if (!window.confirm(`确认永久删除账号「${u.name}」吗？若该成员曾建有孤立个人项目也将被清理。`)) return;
            try {
              const res = await act('admin_delete_user', { id: u.id });
              lastBatchMsg = { message: res.message };
              selectedUsers.delete(u.id);
              await render();
            } catch {}
          }, 'btn-sm btn-danger'),
        );
        listEl.append(el('div', 'admin-item-row', left, actions));
      }
    }

    qInput.oninput = redrawUsers;
    roleFilter.onchange = redrawUsers;
    statusFilter.onchange = redrawUsers;

    const filterBar = el(
      'div',
      'toolbar',
      qInput,
      roleFilter,
      statusFilter,
      btn('全选当前筛选', () => { for (const u of getFiltered()) selectedUsers.add(u.id); redrawUsers(); }, 'btn-sm'),
      btn('反选当前筛选', () => {
        for (const u of getFiltered()) {
          if (selectedUsers.has(u.id)) selectedUsers.delete(u.id);
          else selectedUsers.add(u.id);
        }
        redrawUsers();
      }, 'btn-sm'),
      btn('清空全部已选', () => { selectedUsers.clear(); redrawUsers(); }, 'btn-sm'),
      selectedLabel,
    );
    const batchBar = el('div', 'toolbar', batchOp, batchPwInput, execBatchBtn);

    root.append(filterBar, listEl, targetProjectsBox, batchBar);
    redrawUsers();
  }

  async function renderProjectsTab(root) {
    const { projects } = await act('admin_projects');
    const qInput = el('input', { type: 'search', placeholder: '按项目名称筛选…' });
    const statusFilter = el('select');
    for (const [v, l] of [['', '全部项目状态'], ['active', '进行中'], ['ended', '已结束归档']]) {
      statusFilter.add(new Option(l, v));
    }

    const listEl = el('div', 'admin-check-list');
    const selectedLabel = el('span', 'pill pill-info');

    const getFiltered = () =>
      (projects || []).filter((p) => {
        if (qInput.value.trim() && !String(p.name || '').toLowerCase().includes(qInput.value.trim().toLowerCase())) return false;
        if (statusFilter.value && p.status !== statusFilter.value) return false;
        return true;
      });

    const batchOp = el('select');
    for (const [v, l] of [
      ['set_visible_empty:true', '批量开启：对空账号可见'],
      ['set_visible_empty:false', '批量关闭：对空账号可见'],
      ['lock_visible_empty:true', '批量锁定：空账号可见开关'],
      ['lock_visible_empty:false', '批量解锁：空账号可见开关'],
      ['set_allow_ai:true', '批量允许：组员添加 AI 链接'],
      ['set_allow_ai:false', '批量禁止：组员添加 AI 链接'],
      ['lock_allow_ai:true', '批量锁定：组员 AI 权限开关'],
      ['lock_allow_ai:false', '批量解锁：组员 AI 权限开关'],
      ['gc', '批量清理仓库存储碎片 (GC)'],
      ['finish', '批量结束项目并归档只读'],
      ['delete', '批量彻底删除项目（不进入归档）'],
    ]) {
      batchOp.add(new Option(l, v));
    }

    const execBatchBtn = btn('执行批量项目操作', async () => {
      if (!selectedProjects.size) return;
      const [op, mod] = batchOp.value.split(':');
      const confirmed = ['delete', 'finish'].includes(op);
      if (
        confirmed &&
        !window.confirm(`高风险操作警告：确认对选中的 ${selectedProjects.size} 个项目执行「${batchOp.selectedOptions[0].label}」？`)
      ) {
        return;
      }
      try {
        const res = await act('batch_projects', {
          ids: [...selectedProjects],
          operation: op,
          value: mod ? mod === 'true' : null,
          confirmed: true,
        });
        lastBatchMsg = {
          message: res.message,
          details: [...(res.skipped || []), ...(res.errors || [])].join('；'),
        };
        selectedProjects.clear();
        await render();
      } catch {}
    }, 'accent');

    function redrawProjects() {
      listEl.replaceChildren();
      selectedLabel.textContent = `已保留选中 ${selectedProjects.size} 个项目`;
      execBatchBtn.disabled = selectedProjects.size === 0;
      const filtered = getFiltered();
      if (!filtered.length) {
        listEl.append(el('p', { className: 'muted', text: '无匹配项目记录。' }));
        return;
      }
      for (const p of filtered) {
        const cb = el('input', { type: 'checkbox', checked: selectedProjects.has(p.id) });
        cb.onchange = () => {
          if (cb.checked) selectedProjects.add(p.id);
          else selectedProjects.delete(p.id);
          selectedLabel.textContent = `已保留选中 ${selectedProjects.size} 个项目`;
          execBatchBtn.disabled = selectedProjects.size === 0;
        };
        const locks = [];
        if (p.visible_to_empty) locks.push('空账号可见');
        if (p.visible_to_empty_locked) locks.push('🔒可见已锁');
        if (p.allow_member_ai) locks.push('允许组员AI');
        if (p.allow_member_ai_locked) locks.push('🔒AI已锁');
        const left = el(
          'label',
          'inline-check',
          cb,
          el(
            'div',
            '',
            el('div', 'toolbar', el('strong', { text: p.name }), p.status === 'ended' ? pill('已归档', 'pill-muted') : pill('进行中', 'pill-ok')),
            el('div', {
              className: 'muted',
              text: `成员 ${p.member_count} · 任务 ${p.task_done}/${p.task_total} · 模型 ${p.model_ready_count} · ${locks.join(' / ') || '默认治理策略'}`,
            }),
          ),
        );
        const actions = el(
          'div',
          'toolbar',
          btn('进入查看', () => openProjectById(p.id), 'btn-sm'),
          btn('清理存储', async () => {
            try {
              const res = await act('admin_project_gc', { id: p.id });
              lastBatchMsg = { message: res.message };
              await render();
            } catch {}
          }, 'btn-sm'),
          btn('彻底删除', async () => {
            if (!window.confirm(`高风险操作：确认直接彻底删除项目「${p.name}」吗？此操作不会进入归档，底层仓库和历史将永久清除！`)) return;
            try {
              const res = await act('admin_delete_project', { id: p.id, confirmed: true });
              lastBatchMsg = { message: res.message };
              selectedProjects.delete(p.id);
              await render();
            } catch {}
          }, 'btn-sm btn-danger'),
        );
        listEl.append(el('div', 'admin-item-row', left, actions));
      }
    }

    qInput.oninput = redrawProjects;
    statusFilter.onchange = redrawProjects;
    root.append(
      el(
        'div',
        'toolbar',
        qInput,
        statusFilter,
        btn('全选当前筛选', () => { for (const p of getFiltered()) selectedProjects.add(p.id); redrawProjects(); }, 'btn-sm'),
        btn('清空已选', () => { selectedProjects.clear(); redrawProjects(); }, 'btn-sm'),
        selectedLabel,
      ),
      listEl,
      el('div', 'toolbar', batchOp, execBatchBtn),
    );
    redrawProjects();
  }

  async function renderInvitesTab(root) {
    const { codes } = await act('admin_invite_codes');
    const codeInput = el('input', { placeholder: '新邀请码（3-32位字母/数字/下划线）' });
    const noteInput = el('input', { placeholder: '用途备注（如 2026结构组新成员）' });
    const maxInput = el('input', { type: 'number', value: '0', placeholder: '可用次数（0为不限）' });
    const createBtn = btn('新增邀请码', async () => {
      try {
        const res = await act('admin_create_invite_code', {
          code: codeInput.value.trim(),
          note: noteInput.value.trim(),
          max_uses: Number(maxInput.value) || 0,
        });
        lastBatchMsg = { message: res.message };
        await render();
      } catch {}
    }, 'accent');
    root.append(
      el(
        'div',
        'banner-box',
        el('strong', { text: '新增团队注册邀请码（即配即生效，无需改代码或重启）' }),
        el(
          'div',
          'form-grid',
          el('div', 'field', el('span', { text: '邀请码' }), codeInput),
          el('div', 'field', el('span', { text: '备注' }), noteInput),
          el('div', 'field', el('span', { text: '上限次数（0不限）' }), maxInput),
          createBtn,
        ),
      ),
    );
    for (const c of codes || []) {
      const limitLabel = c.max_uses === 0 ? '不限次数' : `${c.used_count} / ${c.max_uses} 次`;
      root.append(
        el(
          'div',
          'team-row',
          el(
            'div',
            '',
            el('div', 'toolbar', el('strong', { text: c.code }), c.is_active ? pill('启用中', 'pill-ok') : pill('已停用', 'pill-danger')),
            el('div', { className: 'muted', text: `${c.note || '无备注'} · 已用 ${limitLabel} · 创建于 ${formatDate(c.created_at)}` }),
          ),
          el(
            'div',
            'toolbar',
            btn(c.is_active ? '停用' : '启用', async () => {
              await act('admin_update_invite_code', { id: c.id, is_active: !c.is_active });
              await render();
            }, 'btn-sm'),
            btn('删除', async () => {
              if (!window.confirm(`确认删除邀请码「${c.code}」吗？`)) return;
              await act('admin_delete_invite_code', { id: c.id });
              await render();
            }, 'btn-sm btn-danger'),
          ),
        ),
      );
    }
  }

  async function renderApprovalsTab(root) {
    const [{ requests }, { shares }, { logs }] = await Promise.all([
      act('admin_join_requests'),
      act('admin_ai_shares'),
      act('admin_setting_logs'),
    ]);

    root.append(el('h3', { text: `全平台入组申请 (${(requests || []).filter((r) => r.status === 'pending').length} 条待审批)` }));
    for (const r of (requests || []).slice(0, 30)) {
      root.append(
        el(
          'div',
          'team-row',
          el(
            'div',
            '',
            el('strong', { text: `${r.applicant_name} 申请加入「${r.project_name}」` }),
            el('div', { className: 'muted', text: `${r.message || ''} · ${formatDate(r.created_at)} · 状态：${r.status === 'pending' ? '待审批' : r.status === 'approved' ? '已通过' : '已拒绝'}` }),
          ),
          r.status === 'pending'
            ? el(
                'div',
                'toolbar',
                btn('同意入组', async () => { await act('review_join_request', { id: r.id, decision: 'approved' }); await render(); }, 'btn-sm accent'),
                btn('拒绝', async () => { await act('review_join_request', { id: r.id, decision: 'rejected' }); await render(); }, 'btn-sm btn-danger'),
              )
            : null,
        ),
      );
    }

    root.append(el('h3', { style: 'margin-top:10px;', text: `全平台 AI 共享对话审批与治理 (${(shares || []).length} 条)` }));
    for (const s of (shares || []).slice(0, 30)) {
      root.append(
        el(
          'div',
          'team-row',
          el(
            'div',
            '',
            el('strong', { text: `[${s.project_name}] ${s.title}` }),
            el('div', { className: 'muted', text: `${s.source_label} · 平台 ${s.platform} · 审批：${s.approval_status} · 可见性：${s.visibility_scope}${s.visibility_locked ? ' 🔒' : ''}` }),
          ),
          el(
            'div',
            'toolbar',
            s.approval_status === 'pending'
              ? btn('通过', async () => { await act('review_ai_share', { id: s.id, decision: 'approved' }); await render(); }, 'btn-sm accent')
              : null,
            btn(s.visibility_locked ? '解锁范围' : '锁定空账号可见', async () => {
              await act('update_ai_share_visibility', {
                id: s.id,
                visibility_scope: s.visibility_locked ? s.visibility_scope : 'empty_accounts',
                locked: !s.visibility_locked,
              });
              await render();
            }, 'btn-sm'),
            btn('删除', async () => {
              if (!window.confirm(`确定删除 AI 共享记录「${s.title}」吗？`)) return;
              await act('delete_ai_share', { id: s.id });
              await render();
            }, 'btn-sm btn-danger'),
          ),
        ),
      );
    }

    root.append(el('h3', { style: 'margin-top:10px;', text: '全局项目设置变更审计日志' }));
    for (const l of (logs || []).slice(0, 40)) {
      root.append(
        el(
          'div',
          'team-row',
          el('div', '', el('strong', { text: l.summary_zh }), el('div', { className: 'muted', text: `项目「${l.project_name}」· ${l.old_value} → ${l.new_value} · ${formatDate(l.created_at)}` })),
        ),
      );
    }
  }

  async function renderSystemTab(root) {
    const overview = await act('admin_projects');
    const st = overview.storage || {};
    const cfg = overview.settings || {};

    root.append(
      el(
        'div',
        'grid-3',
        el('div', 'stat-box', el('div', { className: 'muted', text: 'Git 元数据仓库占用' }), el('div', { className: 'stat-val', text: formatBytes(st.gitReposBytes) })),
        el('div', 'stat-box', el('div', { className: 'muted', text: 'Git LFS 大模型池占用' }), el('div', { className: 'stat-val', text: formatBytes(st.lfsObjectsBytes) })),
        el('div', 'stat-box', el('div', { className: 'muted', text: '三维预览网格与缩略图缓存' }), el('div', { className: 'stat-val', text: formatBytes(st.modelsCacheBytes) })),
        el('div', 'stat-box', el('div', { className: 'muted', text: '每日进度现场媒体存储' }), el('div', { className: 'stat-val', text: formatBytes(st.progressMediaBytes) })),
      ),
    );

    const maxFiles = el('input', { type: 'number', value: String(cfg.upload_max_files || 2000) });
    const lfsMb = el('input', { type: 'number', value: String(Math.round((cfg.lfs_threshold_bytes || 5242880) / (1024 * 1024))) });
    const holidays = el('input', { value: String(cfg.holidays_json || '[]') });
    root.append(
      el(
        'div',
        'banner-box',
        el('strong', { text: '全局大文件分流与批量上传策略配置' }),
        el(
          'div',
          'form-grid',
          el('div', 'field', el('span', { text: '单批最多文件数' }), maxFiles),
          el('div', 'field', el('span', { text: '自动走 LFS 体积阈值 (MB)' }), lfsMb),
          el('div', 'field', el('span', { text: '法定节假日日期数组 JSON' }), holidays),
          btn('保存系统策略', async () => {
            const res = await act('admin_update_settings', {
              settings: {
                upload_max_files: Number(maxFiles.value) || 2000,
                lfs_threshold_bytes: Math.max(1, Number(lfsMb.value) || 5) * 1024 * 1024,
                holidays_json: holidays.value.trim() || '[]',
              },
            });
            lastBatchMsg = { message: res.message };
            await render();
          }, 'accent'),
        ),
      ),
    );
  }

  return { renderAdminCenter };
}
