import {
  AmbientLight,
  Box3,
  Color,
  DirectionalLight,
  PerspectiveCamera,
  Plane,
  Raycaster,
  Scene,
  SphereGeometry,
  Mesh,
  MeshBasicMaterial,
  Vector2,
  Vector3,
  WebGLRenderer,
} from 'three';
import { GLTFLoader } from 'three/addons/loaders/GLTFLoader.js';
import { OrbitControls } from 'three/addons/controls/OrbitControls.js';

const dialog = document.getElementById('cad-dialog');
const viewport = document.getElementById('cad-viewport');
const info = document.getElementById('cad-status');
const annListEl = document.getElementById('cad-annotations-list');
const pinBtn = document.getElementById('cad-pin-mode');
const pinForm = document.getElementById('cad-pin-form');
const pinTargetLabel = document.getElementById('cad-pin-target');
const pinInput = document.getElementById('cad-pin-input');
const sliceAxisSelect = document.getElementById('cad-slice-axis');
const sliceSlider = document.getElementById('cad-slice-slider');
const sliceValueLabel = document.getElementById('cad-slice-val');

const invoke = (cmd, payload) => window.__TAURI__.core.invoke(cmd, payload);

let active;
let generation = 0;
let currentContext = {};
let pinMode = false;
let pendingHit = null;
let markerMeshes = [];

function scheduleRender() {
  const state = active;
  if (!state || state.frame !== null) return;
  state.frame = requestAnimationFrame(() => {
    state.frame = null;
    if (state === active) state.renderer.render(state.scene, state.camera);
  });
}

function clearMarkers() {
  if (!active) return;
  for (const m of markerMeshes) {
    active.scene.remove(m);
    m.geometry?.dispose();
    m.material?.dispose();
  }
  if (markerMeshes.length) scheduleRender();
  markerMeshes = [];
}

function disposeModel(model) {
  const geometries = new Set();
  const materials = new Set();
  const textures = new Set();
  model.traverse((node) => {
    if (node.geometry) geometries.add(node.geometry);
    for (const material of Array.isArray(node.material) ? node.material : [node.material]) {
      if (material) materials.add(material);
    }
  });
  for (const geometry of geometries) geometry.dispose();
  for (const material of materials) {
    for (const value of Object.values(material)) if (value?.isTexture) textures.add(value);
    material.dispose();
  }
  for (const texture of textures) texture.dispose();
  const images = new Set([...textures].map((texture) => texture.source?.data));
  for (const image of images) image?.close?.();
}

function release() {
  clearMarkers();
  if (!active) return;
  if (active.frame !== null) cancelAnimationFrame(active.frame);
  active.controls.removeEventListener('change', scheduleRender);
  active.controls.dispose();
  active.resize.disconnect();
  disposeModel(active.model);
  active.renderer.dispose();
  active.renderer.forceContextLoss();
  viewport.replaceChildren();
  active = undefined;
}

if (dialog) {
  dialog.addEventListener('close', () => {
    generation++;
    pinMode = false;
    pendingHit = null;
    if (pinForm) pinForm.hidden = true;
    if (pinBtn) pinBtn.setAttribute('aria-pressed', 'false');
    release();
  });
}

function applySlice() {
  if (!active) return;
  const axis = sliceAxisSelect?.value || 'none';
  if (axis === 'none') {
    active.renderer.clippingPlanes = [];
    if (sliceSlider) sliceSlider.disabled = true;
    if (sliceValueLabel) sliceValueLabel.textContent = '关闭';
    scheduleRender();
    return;
  }
  if (sliceSlider) sliceSlider.disabled = false;
  const pct = Number(sliceSlider?.value ?? 100);
  const { min, max } = active.bounds;
  const normal =
    axis === 'x' ? new Vector3(-1, 0, 0) : axis === 'y' ? new Vector3(0, -1, 0) : new Vector3(0, 0, -1);
  const lo = axis === 'x' ? min.x : axis === 'y' ? min.y : min.z;
  const hi = axis === 'x' ? max.x : axis === 'y' ? max.y : max.z;
  const pos = lo + ((hi - lo) * pct) / 100;
  active.clipPlane.set(normal, pos);
  active.renderer.clippingPlanes = [active.clipPlane];
  if (sliceValueLabel) sliceValueLabel.textContent = `${pct}%`;
  scheduleRender();
}

function setStandardView(dirX, dirY, dirZ) {
  if (!active) return;
  const { camera, controls, extent } = active;
  const dist = (extent * 1.55) / Math.min(camera.aspect || 1, 1);
  const dir = new Vector3(dirX, dirY, dirZ).normalize();
  camera.position.copy(dir.multiplyScalar(dist));
  controls.target.set(0, 0, 0);
  controls.update();
}

function renderAnnotationMarker(posArr, colorHex) {
  if (!active || !Array.isArray(posArr) || posArr.length !== 3) return;
  const radius = Math.max(active.extent * 0.015, 0.01);
  const geom = new SphereGeometry(radius, 16, 16);
  const mat = new MeshBasicMaterial({ color: colorHex });
  const mesh = new Mesh(geom, mat);
  mesh.position.set(Number(posArr[0]) || 0, Number(posArr[1]) || 0, Number(posArr[2]) || 0);
  active.scene.add(mesh);
  markerMeshes.push(mesh);
  scheduleRender();
}

async function refreshAnnotations() {
  if (!annListEl) return;
  const revision = generation;
  annListEl.replaceChildren();
  const { projectId, modelPath, commitSha } = currentContext;
  if (!projectId || !modelPath) {
    const p = document.createElement('p');
    p.className = 'muted';
    p.textContent = '当前视图未关联批注上下文。';
    annListEl.append(p);
    return;
  }
  try {
    clearMarkers();
    const res = await invoke('collaborate', {
      request: {
        action: 'annotations',
        id: Number(projectId),
        model_path: modelPath,
        commit_sha: commitSha || null,
      },
    });
    if (revision !== generation) return;
    const list = res.annotations || [];
    if (!list.length) {
      const p = document.createElement('p');
      p.className = 'muted';
      p.textContent = currentContext.writable
        ? '暂无三维批注。点击上方「钉选批注」，再点选模型表面即可添加修改意见。'
        : '暂无三维批注记录。';
      annListEl.append(p);
      return;
    }
    for (const ann of list) {
      let worldPos = null;
      let camState = null;
      try { worldPos = JSON.parse(ann.world_pos_json || 'null'); } catch {}
      try { camState = JSON.parse(ann.camera_json || 'null'); } catch {}
      const rel = ann.view_relation || ann.status;
      if (Array.isArray(worldPos) && worldPos.length === 3) {
        renderAnnotationMarker(worldPos, rel === 'historical' ? 0xd97706 : rel === 'inherited' ? 0x059669 : 0x2563eb);
      }
      const card = document.createElement('div');
      card.className = 'ann-card';
      const head = document.createElement('div');
      head.className = 'ann-card-head';
      const partSpan = document.createElement('strong');
      partSpan.textContent = ann.part_name || '装配体表面';
      const tag = document.createElement('span');
      tag.className = `pill ${rel === 'historical' ? 'pill-warn' : rel === 'inherited' ? 'pill-ok' : 'pill-info'}`;
      tag.textContent = rel === 'historical' ? '历史批注' : rel === 'inherited' ? '延续自旧版' : '当前批注';
      head.append(partSpan, tag);
      const body = document.createElement('p');
      body.textContent = ann.content || '';
      const meta = document.createElement('div');
      meta.className = 'muted';
      meta.textContent = `${ann.author_name || '成员'} · ${(ann.created_at || '').slice(0, 16)}`;
      const actions = document.createElement('div');
      actions.className = 'toolbar';
      const focusBtn = document.createElement('button');
      focusBtn.type = 'button';
      focusBtn.textContent = '定位视角';
      focusBtn.onclick = () => {
        if (!active) return;
        if (camState?.pos && camState?.target) {
          active.camera.position.set(camState.pos[0], camState.pos[1], camState.pos[2]);
          active.controls.target.set(camState.target[0], camState.target[1], camState.target[2]);
          active.controls.update();
        } else if (Array.isArray(worldPos) && worldPos.length === 3) {
          active.controls.target.set(worldPos[0], worldPos[1], worldPos[2]);
          active.controls.update();
        }
        scheduleRender();
      };
      actions.append(focusBtn);
      if (currentContext.writable && ann.canDelete !== false) {
        const delBtn = document.createElement('button');
        delBtn.type = 'button';
        delBtn.textContent = '删除';
        delBtn.onclick = async () => {
          if (!window.confirm('确认删除该条表面批注？')) return;
          try {
            await invoke('collaborate', { request: { action: 'delete_annotation', id: ann.id } });
            await refreshAnnotations();
          } catch (e) {
            info.textContent = e?.message || String(e);
          }
        };
        actions.append(delBtn);
      }
      card.append(head, body, meta, actions);
      annListEl.append(card);
    }
  } catch (err) {
    if (revision !== generation) return;
    const p = document.createElement('p');
    p.className = 'muted';
    p.textContent = err?.message || String(err);
    annListEl.append(p);
  }
}

export async function showModel(job, name, context = {}) {
  const revision = ++generation;
  currentContext = context || {};
  pinMode = false;
  pendingHit = null;
  if (pinForm) pinForm.hidden = true;
  if (pinBtn) {
    pinBtn.hidden = !currentContext.writable || !currentContext.projectId;
    pinBtn.setAttribute('aria-pressed', 'false');
  }
  release();
  document.getElementById('cad-title').textContent = `三维模型预览：${name}`;
  info.textContent = '正在加载三维几何数据…';
  if (!dialog.open) dialog.showModal();

  try {
    const bytes = await invoke('load_cad_preview', { job: Number(job) });
    if (revision !== generation) return;
    const gltf = await new GLTFLoader().parseAsync(bytes, '');
    if (revision !== generation) {
      disposeModel(gltf.scene);
      return;
    }
    const model = gltf.scene;
    const bounds = new Box3().setFromObject(model);
    if (bounds.isEmpty()) throw new Error('当前模型文件未包含可渲染的三维几何体。');

    const center = bounds.getCenter(new Vector3());
    const extent = bounds.getSize(new Vector3()).length() || 1;
    model.position.sub(center);
    const shiftedBounds = new Box3().setFromObject(model);

    const renderer = new WebGLRenderer({ antialias: true });
    renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2));
    renderer.localClippingEnabled = true;

    const scene = new Scene();
    scene.background = new Color(0xf1f5f9);
    scene.add(model, new AmbientLight(0xffffff, 1.4));
    const keyLight = new DirectionalLight(0xffffff, 1.9);
    keyLight.position.set(5, 8, 6);
    const fillLight = new DirectionalLight(0xe2e8f0, 0.9);
    fillLight.position.set(-5, -3, -4);
    scene.add(keyLight, fillLight);

    const camera = new PerspectiveCamera(40, 1, Math.max(extent / 1000, 0.0001), extent * 25);
    const controls = new OrbitControls(camera, renderer.domElement);
    const clipPlane = new Plane(new Vector3(-1, 0, 0), 0);

    const fit = () => setStandardView(1, 0.72, 1);
    document.getElementById('cad-fit').onclick = fit;
    document.getElementById('cad-view-front').onclick = () => setStandardView(0, 0, 1);
    document.getElementById('cad-view-top').onclick = () => setStandardView(0, 1, 0.001);
    document.getElementById('cad-view-right').onclick = () => setStandardView(1, 0, 0);

    if (sliceAxisSelect) {
      sliceAxisSelect.value = 'none';
      sliceAxisSelect.onchange = applySlice;
    }
    if (sliceSlider) {
      sliceSlider.value = '100';
      sliceSlider.disabled = true;
      sliceSlider.oninput = applySlice;
    }

    const raycaster = new Raycaster();
    renderer.domElement.addEventListener('click', (ev) => {
      if (!pinMode || !active) return;
      const rect = renderer.domElement.getBoundingClientRect();
      const ndc = new Vector2(
        ((ev.clientX - rect.left) / rect.width) * 2 - 1,
        -((ev.clientY - rect.top) / rect.height) * 2 + 1,
      );
      raycaster.setFromCamera(ndc, active.camera);
      const hits = raycaster.intersectObject(active.model, true);
      if (!hits.length) {
        info.textContent = '请点击模型实体表面来选取钉选批注位置。';
        return;
      }
      const h = hits[0];
      const pt = h.point;
      const norm = h.face ? h.face.normal.clone() : new Vector3(0, 1, 0);
      const partName = h.object?.name || name;
      pendingHit = {
        partName,
        worldPos: [pt.x, pt.y, pt.z],
        localPos: [pt.x, pt.y, pt.z],
        normal: [norm.x, norm.y, norm.z],
        cameraState: {
          pos: [active.camera.position.x, active.camera.position.y, active.camera.position.z],
          target: [active.controls.target.x, active.controls.target.y, active.controls.target.z],
        },
      };
      if (pinTargetLabel) pinTargetLabel.textContent = `已选中构件：${partName}`;
      if (pinForm) pinForm.hidden = false;
      if (pinInput) pinInput.focus();
      info.textContent = `已在「${partName}」拾取三维坐标，请在右侧输入批注内容。`;
    });

    const resize = new ResizeObserver(() => {
      camera.aspect = viewport.clientWidth / Math.max(1, viewport.clientHeight);
      camera.updateProjectionMatrix();
      renderer.setSize(viewport.clientWidth, viewport.clientHeight, false);
      scheduleRender();
    });
    viewport.append(renderer.domElement);
    active = { model, scene, renderer, camera, controls, resize, bounds: shiftedBounds, extent, clipPlane, frame: null };
    controls.addEventListener('change', scheduleRender);
    resize.observe(viewport);
    fit();
    scheduleRender();
    info.textContent = '左键拖动旋转 · 滚轮缩放 · 右键拖动平移 · 可剖切查看内部干涉或表面钉选批注';
    await refreshAnnotations();
  } catch (error) {
    if (revision === generation) {
      release();
      info.textContent = error?.message || String(error);
    }
  }
}

if (pinBtn) {
  pinBtn.onclick = () => {
    pinMode = !pinMode;
    pinBtn.setAttribute('aria-pressed', String(pinMode));
    if (!pinMode && pinForm) pinForm.hidden = true;
    info.textContent = pinMode
      ? '已开启钉选模式：请在三维零件表面点击需要批注的位置'
      : '已退出钉选模式，可自由旋转缩放浏览模型';
  };
}

if (pinForm) {
  pinForm.onsubmit = async (ev) => {
    ev.preventDefault();
    if (!pendingHit || !currentContext.projectId) return;
    const text = (pinInput?.value || '').trim();
    if (!text) return;
    try {
      await invoke('collaborate', {
        request: {
          action: 'add_annotation',
          id: Number(currentContext.projectId),
          model_path: currentContext.modelPath,
          commit_sha: currentContext.commitSha || 'HEAD',
          part_name: pendingHit.partName,
          local_pos: pendingHit.localPos,
          world_pos: pendingHit.worldPos,
          normal: pendingHit.normal,
          camera_state: pendingHit.cameraState,
          content: text,
        },
      });
      if (pinInput) pinInput.value = '';
      pinForm.hidden = true;
      pinMode = false;
      if (pinBtn) pinBtn.setAttribute('aria-pressed', 'false');
      pendingHit = null;
      await refreshAnnotations();
      info.textContent = '三维表面批注已保存并关联至当前模型版本！';
    } catch (err) {
      info.textContent = err?.message || String(err);
    }
  };
}
