<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { open } from '@tauri-apps/plugin-dialog';
import { openUrl } from '@tauri-apps/plugin-opener';
import { fetch as httpFetch } from '@tauri-apps/plugin-http';

interface UsbDrive {
  device: string;
  letter: string;
  label: string;
  size_bytes: number;
}

interface StickVolume {
  letter: string;
  cfg_path: string;
  debug_logs: boolean;
}

type Step = 'drive' | 'image' | 'build' | 'confirm' | 'flashing' | 'done';

const step = ref<Step>('drive');
const drives = ref<UsbDrive[]>([]);
const selectedDrive = ref<UsbDrive | null>(null);
const imagePath = ref('');
const imageSize = ref(0);
const isAdmin = ref(false);
const loading = ref(false);
const error = ref('');
const progress = ref(0);
const speed = ref(0);
const flashError = ref('');
const refreshing = ref(false);

// Build pipeline state
const buildPhase = ref<'idle' | 'prepare' | 'build' | 'done' | 'error'>('idle');
const buildLog = ref<string[]>([]);
const buildError = ref('');
const buildDistro = ref('');
const buildResultPath = ref('');
const releasesInfo = ref('');
const checkingReleases = ref(false);
const termRef = ref<HTMLElement | null>(null);
// Heartbeat: how long since the last log line (the extraction phase is silent).
const lastBuildEventAt = ref(Date.now());
const tick = ref(0);
const quietSeconds = computed(() => {
  tick.value; // reactive dependency
  return Math.floor((Date.now() - lastBuildEventAt.value) / 1000);
});

// AI assistant state
const settingsOpen = ref(false);
type AiProvider = 'gemini' | 'openai';
const aiProvider = ref<AiProvider>('gemini');
const aiBaseUrl = ref('https://generativelanguage.googleapis.com');
const aiModel = ref('gemini-2.5-flash');
const aiKey = ref('');
const keyInput = ref('');
const baseUrlInput = ref('');
const modelInput = ref('');
const aiThinking = ref(false);
const aiAnswer = ref('');

const AI_DEFAULTS: Record<AiProvider, { url: string; model: string }> = {
  gemini: { url: 'https://generativelanguage.googleapis.com', model: 'gemini-2.5-flash' },
  openai: { url: 'https://api.openai.com/v1', model: 'gpt-4o-mini' },
};

// Post-flash stick setup
const stick = ref<StickVolume | null>(null);
const stickDebug = ref(false);

let unlisteners: (() => void)[] = [];
let lastEvent: { t: number; written: number } | null = null;

// Work session: the whole pipeline state, auto-saved and restored on launch.
const sessionRestored = ref(false);
let logSaveCounter = 0;

async function persistSession() {
  const data = {
    step: step.value,
    selectedDrive: selectedDrive.value,
    imagePath: imagePath.value,
    imageSize: imageSize.value,
    buildPhase: buildPhase.value,
    buildLog: buildLog.value.slice(-300),
    buildError: buildError.value,
    recoveryZipPath: recoveryZipPath.value,
  };
  await invoke('set_setting', { key: 'work_session', value: JSON.stringify(data) }).catch(() => {});
}

async function restoreSession() {
  const raw = await invoke<string | null>('get_setting', { key: 'work_session' }).catch(() => null);
  if (!raw) return;
  try {
    const d = JSON.parse(raw);
    if (d.selectedDrive) selectedDrive.value = d.selectedDrive;
    if (d.imagePath) { imagePath.value = d.imagePath; }
    if (d.imageSize) imageSize.value = d.imageSize;
    if (d.buildLog?.length) buildLog.value = d.buildLog;
    if (d.buildError) buildError.value = d.buildError;
    if (d.recoveryZipPath) recoveryZipPath.value = d.recoveryZipPath;
    const wasBuilding = d.buildPhase === 'prepare' || d.buildPhase === 'build';
    buildPhase.value = wasBuilding ? 'error' : (d.buildPhase ?? 'idle');
    if (wasBuilding) buildError.value = 'Программа перезапустилась во время сборки. Нажми «Попробовать снова» — докачается с места обрыва.';
    if (d.step === 'flashing') step.value = 'confirm';
    else if (d.step === 'done') step.value = 'drive';
    else if (typeof d.step === 'string') step.value = d.step;
    if (buildLog.value.length > 0 || imagePath.value || selectedDrive.value) {
      sessionRestored.value = true;
      setTimeout(() => (sessionRestored.value = false), 8000);
    }
  } catch { /* corrupt session file — start fresh */ }
}

const gb = (bytes: number) => `${(bytes / 1e9).toFixed(1)} ГБ`;

const imageTooBig = computed(
  () => selectedDrive.value !== null && imageSize.value > selectedDrive.value.size_bytes,
);

const stepIndex = computed(
  () => ({ drive: 0, image: 1, build: 1, confirm: 1, flashing: 2, done: 2 })[step.value],
);

const circumference = 2 * Math.PI * 52;
const dashOffset = computed(() => circumference * (1 - progress.value));

const buildPhaseLabel = computed(
  () =>
    ({
      prepare: `Готовлю окружение (WSL: ${buildDistro.value})`,
      build: 'Собираю образ — качаю Google recovery, потом Docker-сборка',
      done: 'Готово!',
      error: 'Ошибка сборки',
      idle: '',
    })[buildPhase.value],
);

async function refreshDrives() {
  refreshing.value = true;
  error.value = '';
  try {
    drives.value = await invoke<UsbDrive[]>('list_usb_drives');
    isAdmin.value = await invoke<boolean>('is_admin');
  } catch (e) {
    error.value = String(e);
  } finally {
    loading.value = false;
    setTimeout(() => (refreshing.value = false), 450);
  }
}

function pickDrive(d: UsbDrive) {
  selectedDrive.value = d;
  step.value = 'image';
  void persistSession();
}

async function pickImage() {
  const file = await open({
    multiple: false,
    filters: [
      { name: 'Образы и recovery', extensions: ['img', 'iso', 'bin', 'zip'] },
    ],
  });
  if (typeof file !== 'string') return;
  recoveryZipPath.value = '';
  if (file.toLowerCase().endsWith('.zip')) {
    // Google recovery.zip: not flashable directly, but the build can consume
    // it instead of downloading 7.7 GB. Route it into the build pipeline.
    recoveryZipPath.value = file;
    await openDistroPicker();
    return;
  }
  await useImage(file);
}

async function useImage(path: string) {
  imagePath.value = path;
  imageSize.value = await invoke<number>('image_size', { path }).catch(() => 0);
  if (imageSize.value > 0) step.value = 'confirm';
  void persistSession();
}

// Distro picker: which WSL distro should the program build in?
const distroPickerOpen = ref(false);
const distros = ref<string[]>([]);
const chosenDistro = ref<string>('');
const installingDistro = ref(false);
// A user-provided Google recovery.zip: used instead of downloading 7.7 GB.
const recoveryZipPath = ref('');

async function refreshDistros() {
  distros.value = await invoke<string[]>('list_wsl_distros').catch(() => []);
  if (!distros.value.includes(chosenDistro.value)) {
    chosenDistro.value = distros.value[0] ?? '';
  }
}

async function openDistroPicker() {
  await refreshDistros();
  distroPickerOpen.value = true;
}

function confirmDistro() {
  distroPickerOpen.value = false;
  void startBuild(chosenDistro.value || undefined, recoveryZipPath.value || undefined);
}

async function installNewDistro() {
  installingDistro.value = true;
  distroPickerOpen.value = false;
  buildPhase.value = 'prepare';
  buildLog.value = [];
  buildError.value = '';
  aiAnswer.value = '';
  step.value = 'build';
  try {
    await invoke('install_builder_distro');
  } catch (e) {
    buildPhase.value = 'error';
    buildError.value = String(e);
  } finally {
    installingDistro.value = false;
  }
}

async function startBuild(distro?: string, recoveryZip?: string) {
  buildPhase.value = 'prepare';
  buildLog.value = [];
  buildError.value = '';
  aiAnswer.value = '';
  buildResultPath.value = '';
  step.value = 'build';
  try {
    await invoke('start_build', { distro: distro ?? null, recoveryZip: recoveryZip ?? null });
  } catch (e) {
    buildPhase.value = 'error';
    buildError.value = String(e);
  }
}

async function cancelBuild() {
  await invoke('cancel_build').catch(() => {});
}

async function checkReleases() {
  checkingReleases.value = true;
  releasesInfo.value = '';
  try {
    const res = await httpFetch(
      'https://api.github.com/repos/linuxkid473/gbos-x86/releases?per_page=30',
    );
    const releases = (await res.json()) as {
      tag_name: string;
      assets: { name: string; browser_download_url: string; size: number }[];
    }[];
    const found: { tag: string; url: string; size: number }[] = [];
    for (const r of releases) {
      for (const a of r.assets) {
        if (a.name.toLowerCase().endsWith('.img')) {
          found.push({ tag: r.tag_name, url: a.browser_download_url, size: a.size });
        }
      }
    }
    releasesInfo.value =
      found.length === 0
        ? 'Готовых образов в релизах пока нет — собери образ сам, это займёт около часа.'
        : `Найдено образов: ${found.length}. Последний: ${found[0].tag} (${gb(found[0].size)}).`;
  } catch (e) {
    releasesInfo.value = `Не удалось проверить релизы: ${e}`;
  } finally {
    checkingReleases.value = false;
  }
}

async function askGemini(question: string, logTail: string) {
  if (!aiKey.value && aiProvider.value === 'gemini') {
    settingsOpen.value = true;
    return;
  }
  aiThinking.value = true;
  aiAnswer.value = '';
  const prompt =
    'Ты — эксперт по проекту gbos-x86 (запуск Googlebook OS на обычных ноутбуках через ' +
    'сборку из recovery-образа Google). Отвечай по-русски, кратко и по делу, с конкретными ' +
    'шагами и командами. Вопрос пользователя:\n\n' +
    question +
    '\n\nПоследние строки лога сборки:\n' +
    logTail;
  try {
    let text = '';
    if (aiProvider.value === 'gemini') {
      const url = `${aiBaseUrl.value.replace(/\/$/, '')}/v1beta/models/${aiModel.value}:generateContent?key=${encodeURIComponent(aiKey.value)}`;
      const res = await httpFetch(url, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ contents: [{ parts: [{ text: prompt }] }] }),
      });
      const data = (await res.json()) as {
        candidates?: { content?: { parts?: { text?: string }[] } }[];
        error?: { message?: string };
      };
      text =
        data.candidates?.[0]?.content?.parts?.map((p) => p.text ?? '').join('') ||
        data.error?.message ||
        'Пустой ответ от модели.';
    } else {
      // Any OpenAI-compatible endpoint: OpenAI, a proxy, Ollama, LM Studio…
      const url = `${aiBaseUrl.value.replace(/\/$/, '')}/chat/completions`;
      const headers: Record<string, string> = { 'content-type': 'application/json' };
      if (aiKey.value) headers.authorization = `Bearer ${aiKey.value}`;
      const res = await httpFetch(url, {
        method: 'POST',
        headers,
        body: JSON.stringify({
          model: aiModel.value,
          messages: [{ role: 'user', content: prompt }],
        }),
      });
      const data = (await res.json()) as {
        choices?: { message?: { content?: string } }[];
        error?: { message?: string };
      };
      text =
        data.choices?.[0]?.message?.content ||
        data.error?.message ||
        'Пустой ответ от модели.';
    }
    aiAnswer.value = text;
  } catch (e) {
    aiAnswer.value = `Ошибка запроса к ИИ: ${e}`;
  } finally {
    aiThinking.value = false;
  }
}

function askAiAboutBuildError() {
  void askGemini(
    'Сборка образа gbOS86 через ./build.sh --standard в WSL завершилась ошибкой. ' +
      'Объясни причину и что сделать, чтобы собрать успешно.',
    buildLog.value.slice(-60).join('\n'),
  );
}

// ---------- AI agent: acts on its own, not just advises ----------
interface AgentMsg {
  role: 'user' | 'assistant' | 'action' | 'result' | 'summary' | 'error';
  text: string;
}
const agentOpen = ref(false);
const agentBusy = ref(false);
const agentInput = ref('');
const agentMsgs = ref<AgentMsg[]>([]);
const agentStopRequested = ref(false);
// Agent chat sessions on disk.
interface AgentSessionMeta { id: string; title: string; updated: number; msgs: AgentMsg[] }
const agentSessions = ref<AgentSessionMeta[]>([]);
const agentSessionId = ref<string>(crypto.randomUUID());
const showAgentSessions = ref(false);

async function refreshAgentSessions() {
  agentSessions.value = await invoke<AgentSessionMeta[]>('list_sessions').catch(() => []);
}

async function saveAgentSession() {
  if (agentMsgs.value.length === 0) return;
  const first = agentMsgs.value.find((m) => m.role === 'user');
  const title = (first?.text ?? 'Сессия').slice(0, 44);
  await invoke('save_session', {
    id: agentSessionId.value,
    title,
    msgs: agentMsgs.value.map((m) => ({ role: m.role, text: m.text })),
  }).catch(() => {});
  await refreshAgentSessions();
}

function newAgentSession() {
  agentSessionId.value = crypto.randomUUID();
  agentMsgs.value = [];
  showAgentSessions.value = false;
}

async function loadAgentSession(id: string) {
  const meta = agentSessions.value.find((s) => s.id === id);
  if (!meta) return;
  agentSessionId.value = id;
  agentMsgs.value = meta.msgs ?? [];
  showAgentSessions.value = false;
}

async function deleteAgentSession(id: string) {
  await invoke('delete_session', { id }).catch(() => {});
  if (id === agentSessionId.value) newAgentSession();
  await refreshAgentSessions();
}

function agentSysPrompt(task: string, logTail: string) {
  return [
    'Ты — автономный ИИ-агент внутри программы GBOS Maker (Windows). Ты сам решаешь проблемы,',
    'а не только советуешь. Твои инструменты — верни СТРОГО один JSON-объект без пояснений:',
    '{"action":"run","script":"<bash для WSL Ubuntu от root>"} — выполнить команду, вернётся вывод',
    '{"action":"read","path":"<Windows-путь или \\\\wsl$\\Ubuntu\\...>"} — прочитать файл',
    '{"action":"write","path":"...","content":"..."} — записать файл',
    '{"action":"finish","summary":"<что сделал и что вышло, по-русски>"}',
    'Правила: работай сам, вопросов не задавай; не пиши в /mnt/c и /mnt/d; длинные команды',
    'через скрипты-файлы в /root; если путь не уверен — сначала ls/найди. Лимит ~10 действий.',
    '',
    'ЗАДАЧА: ' + task,
    logTail ? '\nКОНТЕКСТ (хвост лога):\n' + logTail : '',
  ].join('\n');
}

function extractJson(text: string): Record<string, unknown> | null {
  const cleaned = text.replace(/```json|```/g, '');
  const start = cleaned.indexOf('{');
  if (start < 0) return null;
  let depth = 0;
  for (let i = start; i < cleaned.length; i++) {
    if (cleaned[i] === '{') depth++;
    else if (cleaned[i] === '}') {
      depth--;
      if (depth === 0) {
        try {
          return JSON.parse(cleaned.slice(start, i + 1));
        } catch {
          return null;
        }
      }
    }
  }
  return null;
}

async function callModel(prompt: string): Promise<string> {
  if (aiProvider.value === 'gemini') {
    const url = `${aiBaseUrl.value.replace(/\/$/, '')}/v1beta/models/${aiModel.value}:generateContent?key=${encodeURIComponent(aiKey.value)}`;
    const res = await httpFetch(url, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        contents: [
          { role: 'user', parts: [{ text: prompt }] },
        ],
        generationConfig: { temperature: 0.2 },
      }),
    });
    const data = (await res.json()) as {
      candidates?: { content?: { parts?: { text?: string }[] } }[];
      error?: { message?: string };
    };
    return (
      data.candidates?.[0]?.content?.parts?.map((p) => p.text ?? '').join('') ||
      data.error?.message ||
      ''
    );
  }
  const url = `${aiBaseUrl.value.replace(/\/$/, '')}/chat/completions`;
  const headers: Record<string, string> = { 'content-type': 'application/json' };
  if (aiKey.value) headers.authorization = `Bearer ${aiKey.value}`;
  const res = await httpFetch(url, {
    method: 'POST',
    headers,
    body: JSON.stringify({
      model: aiModel.value,
      temperature: 0.2,
      messages: [{ role: 'user', content: prompt }],
    }),
  });
  const data = (await res.json()) as {
    choices?: { message?: { content?: string } }[];
    error?: { message?: string };
  };
  return data.choices?.[0]?.message?.content || data.error?.message || '';
}

async function runAgent(task: string, logTail = '') {
  if (agentBusy.value) return;
  agentBusy.value = true;
  agentStopRequested.value = false;
  agentOpen.value = true;
  agentMsgs.value.push({ role: 'user', text: task });
  try {
    let context = '';
    let stopped = false;
    for (let step = 0; step < 10; step++) {
      if (agentStopRequested.value) {
        stopped = true;
        break;
      }
      const reply = await callModel(agentSysPrompt(task + context, logTail));
      if (agentStopRequested.value) {
        stopped = true;
        break;
      }
      const act = extractJson(reply);
      if (!act) {
        agentMsgs.value.push({ role: 'assistant', text: reply.trim() || '(пустой ответ)' });
        break;
      }
      if (act.action === 'finish') {
        agentMsgs.value.push({ role: 'summary', text: String(act.summary ?? 'Готово') });
        break;
      }
      if (act.action === 'run') {
        const script = String(act.script ?? '');
        agentMsgs.value.push({ role: 'action', text: script });
        const out = await invoke<string>('agent_run', { distro: null, script }).catch((e) => `ОШИБКА: ${e}`);
        if (agentStopRequested.value) {
          stopped = true;
          break;
        }
        context = `\nРезультат команды:\n${out.slice(-3000)}`;
        agentMsgs.value.push({ role: 'result', text: out.trim().slice(-1500) || '(вывод пуст)' });
      } else if (act.action === 'read') {
        const path = String(act.path ?? '');
        agentMsgs.value.push({ role: 'action', text: `читаю ${path}` });
        const out = await invoke<string>('agent_read_file', { path }).catch((e) => `ОШИБКА: ${e}`);
        context = `\nСодержимое файла:\n${String(out).slice(-3000)}`;
        agentMsgs.value.push({ role: 'result', text: String(out).slice(-1500) || '(файл пуст)' });
      } else if (act.action === 'write') {
        const path = String(act.path ?? '');
        agentMsgs.value.push({ role: 'action', text: `пишу ${path}` });
        await invoke('agent_write_file', { path, content: String(act.content ?? '') });
        context = `\nФайл записан: ${path}`;
        agentMsgs.value.push({ role: 'result', text: `записано: ${path}` });
      } else {
        agentMsgs.value.push({ role: 'error', text: `Неизвестное действие: ${JSON.stringify(act)}` });
        break;
      }
    }
    if (stopped) {
      agentMsgs.value.push({ role: 'error', text: 'Остановлено по кнопке Стоп.' });
      await invoke('agent_stop').catch(() => {});
    }
  } catch (e) {
    agentMsgs.value.push({ role: 'error', text: String(e) });
  } finally {
    agentBusy.value = false;
    await saveAgentSession();
  }
}

function agentFixBuild() {
  agentOpen.value = true;
  void runAgent(
    'Сборка образа gbOS86 (./build.sh --standard в WSL от root) упала с ошибкой. ' +
      'Найди причину, исправь и запусти сборку заново. Образ считается готовым, когда ' +
      'в /root/gbos-x86/dist/ появится gbOS86-*.img.',
    buildLog.value.slice(-80).join('\n'),
  );
}

function agentSend() {
  const task = agentInput.value.trim();
  if (!task || agentBusy.value) return;
  agentInput.value = '';
  const logTail =
    step.value === 'build'
      ? buildLog.value.slice(-60).join('\n')
      : 'Программа на экране: ' + step + '. Флешка: ' + (selectedDrive.value?.label ?? 'не выбрана');
  void runAgent(task, logTail);
}

function setProvider(p: AiProvider) {
  aiProvider.value = p;
  baseUrlInput.value = AI_DEFAULTS[p].url;
  modelInput.value = AI_DEFAULTS[p].model;
}

async function openSettings() {
  keyInput.value = aiKey.value;
  baseUrlInput.value = aiBaseUrl.value;
  modelInput.value = aiModel.value;
  settingsOpen.value = true;
}

async function saveKey() {
  aiKey.value = keyInput.value.trim();
  aiBaseUrl.value = baseUrlInput.value.trim() || AI_DEFAULTS[aiProvider.value].url;
  aiModel.value = modelInput.value.trim() || AI_DEFAULTS[aiProvider.value].model;
  await invoke('set_setting', { key: 'ai_provider', value: aiProvider.value });
  await invoke('set_setting', { key: 'ai_base_url', value: aiBaseUrl.value });
  await invoke('set_setting', { key: 'ai_model', value: aiModel.value });
  await invoke('set_setting', { key: 'ai_key', value: aiKey.value });
  settingsOpen.value = false;
}

async function startFlash() {
  if (!selectedDrive.value) return;
  step.value = 'flashing';
  flashError.value = '';
  progress.value = 0;
  speed.value = 0;
  lastEvent = null;
  try {
    await invoke('write_image', {
      device: selectedDrive.value.device,
      imagePath: imagePath.value,
    });
    step.value = 'done';
    await checkStick();
  } catch (e) {
    flashError.value = String(e);
  }
}

async function checkStick() {
  stick.value = await invoke<StickVolume | null>('find_gbos_stick').catch(() => null);
  stickDebug.value = stick.value?.debug_logs ?? false;
}

async function toggleDebug() {
  if (!stick.value) return;
  await invoke('set_debug_logs', {
    cfgPath: stick.value.cfg_path,
    enabled: stickDebug.value,
  }).catch(() => {});
  await checkStick();
}

async function makeAdmin() {
  try {
    await invoke('elevate');
  } catch (e) {
    error.value = String(e);
  }
}

function restart() {
  step.value = 'drive';
  selectedDrive.value = null;
  imagePath.value = '';
  imageSize.value = 0;
  progress.value = 0;
  stick.value = null;
  recoveryZipPath.value = '';
  buildLog.value = [];
  buildPhase.value = 'idle';
  buildError.value = '';
  void invoke('set_setting', { key: 'work_session', value: '' });
  void refreshDrives();
}

watch(buildLog, () => {
  void nextTick(() => {
    if (termRef.value) termRef.value.scrollTop = termRef.value.scrollHeight;
  });
});

onMounted(async () => {
  unlisteners.push(
    await listen<{ written: number; total: number }>('flash-progress', (e) => {
      progress.value = Math.min(1, e.payload.written / Math.max(1, e.payload.total));
      const now = performance.now();
      if (lastEvent) {
        const dt = (now - lastEvent.t) / 1000;
        const dw = e.payload.written - lastEvent.written;
        if (dt > 0.2) speed.value = dw / dt;
      }
      lastEvent = { t: now, written: e.payload.written };
    }),
    await listen<string>('build-log', (e) => {
      lastBuildEventAt.value = Date.now();
      buildLog.value.push(e.payload);
      if (buildLog.value.length > 400) buildLog.value.splice(0, buildLog.value.length - 400);
      // Persist the work session roughly every 10 log lines.
      if (++logSaveCounter % 10 === 0) void persistSession();
    }),
    await listen<{ phase: string; distro?: string; image?: string; error?: string }>(
      'build-state',
      (e) => {
        if (e.payload.phase === 'prepare') buildDistro.value = e.payload.distro ?? '';
        if (e.payload.phase === 'build') buildPhase.value = 'build';
        if (e.payload.phase === 'done') {
          buildPhase.value = 'done';
          buildResultPath.value = e.payload.image ?? '';
          void useImage(buildResultPath.value);
          void persistSession();
        }
        if (e.payload.phase === 'error') {
          buildPhase.value = 'error';
          buildError.value = e.payload.error ?? 'Неизвестная ошибка';
          void persistSession();
          // AI autopilot: with a key configured, diagnose failures without being asked.
          if (aiKey.value || (aiProvider.value === 'openai' && aiBaseUrl.value)) void askAiAboutBuildError();
        }
        if (e.payload.phase === 'distro-ready') {
          void refreshDistros();
        }
      },
    ),
  );
  aiProvider.value = ((await invoke<string | null>('get_setting', { key: 'ai_provider' }).catch(() => null)) as AiProvider) || 'gemini';
  aiBaseUrl.value = (await invoke<string | null>('get_setting', { key: 'ai_base_url' }).catch(() => null)) ?? AI_DEFAULTS[aiProvider.value].url;
  aiModel.value = (await invoke<string | null>('get_setting', { key: 'ai_model' }).catch(() => null)) ?? AI_DEFAULTS[aiProvider.value].model;
  aiKey.value = (await invoke<string | null>('get_setting', { key: 'ai_key' }).catch(() => null)) ?? '';
  await restoreSession();
  void refreshDrives();
});

onBeforeUnmount(() => unlisteners.forEach((u) => u()));

let poll: number | undefined;
onMounted(() => {
  poll = window.setInterval(() => {
    tick.value++;
    if (step.value === 'drive') void refreshDrives();
  }, 1000);
});
onBeforeUnmount(() => window.clearInterval(poll));
</script>

<template>
  <main class="screen">
    <div class="glow glow-a" />
    <div class="glow glow-b" />

    <header class="top">
      <div class="brand">
        <div class="brand-mark">
          <svg viewBox="0 0 24 24" class="ico"><path d="M12 2a3 3 0 0 1 3 3v1h1a2 2 0 0 1 2 2v4.09a6 6 0 1 1-12 0V8a2 2 0 0 1 2-2h1V5a3 3 0 0 1 3-3Zm-1 4h2V5a1 1 0 1 0-2 0v1Z"/></svg>
        </div>
        <div>
          <h1>GBOS Maker</h1>
          <p>Googlebook OS на любом ноутбуке</p>
        </div>
      </div>
      <button v-if="!isAdmin" class="chip chip-warn" @click="makeAdmin">
        <svg viewBox="0 0 24 24" class="ico-16"><path d="M12 2 4 5v6c0 5 3.4 9.4 8 11 4.6-1.6 8-6 8-11V5l-8-3Z"/></svg>
        Дать права администратора
      </button>
      <span v-else class="chip chip-ok">
        <svg viewBox="0 0 24 24" class="ico-16"><path d="m9.55 17.05-4.6-4.6 1.42-1.4 3.18 3.17L17.4 6.4l1.42 1.42-9.27 9.24Z"/></svg>
        Права администратора
      </span>
      <button class="icon-btn" title="ИИ-агент — попроси что угодно" @click="agentOpen = true">
        <svg viewBox="0 0 24 24" class="ico-18"><path d="M12 2l1.9 5.6L19.5 9.5l-5.6 1.9L12 17l-1.9-5.6L4.5 9.5l5.6-1.9L12 2Zm6 12 .95 2.8L21.75 17.75l-2.8.95L18 21.5l-.95-2.8-2.8-.95 2.8-.95L18 14Z"/></svg>
      </button>
      <button class="icon-btn" title="Настройки ИИ" @click="openSettings">
        <svg viewBox="0 0 24 24" class="ico-18"><path d="m19.4 13 .1-1-.1-1 2.1-1.6-2-3.5-2.5 1a7 7 0 0 0-1.7-1L15 2.5h-4l-.4 2.4a7 7 0 0 0-1.7 1l-2.4-1-2 3.5L6.5 10l-.1 1 .1 1-2.1 1.6 2 3.5 2.5-1a7 7 0 0 0 1.7 1l.4 2.4h4l.4-2.4a7 7 0 0 0 1.7-1l2.4 1 2-3.5-2.1-1.6ZM13 15a3 3 0 1 1 0-6 3 3 0 0 1 0 6Z" transform="translate(-1)"/></svg>
      </button>
    </header>

    <!-- Stepper -->
    <transition name="fade">
      <div v-if="sessionRestored" class="session-banner">
        <svg viewBox="0 0 24 24" class="ico-16"><path d="M13 3a9 9 0 0 0-9 9H1l3.9 3.9.1.1L9 12H6a7 7 0 1 1 2 4.9l-1.4 1.4A9 9 0 1 0 13 3Zm-1 5v5l4.3 2.5.7-1.2-3.5-2V8H12Z"/></svg>
        Прошлая сессия восстановлена — логи и выбор на месте
      </div>
    </transition>

    <nav v-if="step !== 'flashing'" class="stepper">
      <template v-for="(s, i) in ['Флешка', 'Образ', 'Запись']" :key="s">
        <span v-if="i > 0" class="step-line" :class="{ done: stepIndex >= i }" />
        <span class="step-pill" :class="{ active: stepIndex === i, done: stepIndex > i }">
          <svg v-if="stepIndex > i" viewBox="0 0 24 24" class="ico-14"><path d="m9.55 17.05-4.6-4.6 1.42-1.4 3.18 3.17L17.4 6.4l1.42 1.42-9.27 9.24Z"/></svg>
          <template v-else>{{ i + 1 }}</template>
          {{ s }}
        </span>
      </template>
    </nav>

    <!-- STEP 1: DRIVE -->
    <transition name="page" mode="out-in">
      <section v-if="step === 'drive'" key="drive">
        <div class="hero">
          <h2>Выбери флешку</h2>
          <p>Накопитель появится здесь автоматически, как только ты его вставишь.</p>
        </div>

        <div v-if="loading && drives.length === 0" class="empty pulse">
          <div class="empty-ico"><svg viewBox="0 0 24 24" class="ico-28"><path d="M12 2a3 3 0 0 1 3 3v1h1a2 2 0 0 1 2 2v4.09a6 6 0 1 1-12 0V8a2 2 0 0 1 2-2h1V5a3 3 0 0 1 3-3Z"/></svg></div>
          Ищу накопители…
        </div>

        <div v-else-if="drives.length === 0" class="empty pulse">
          <div class="empty-ico"><svg viewBox="0 0 24 24" class="ico-28"><path d="M12 2a3 3 0 0 1 3 3v1h1a2 2 0 0 1 2 2v4.09a6 6 0 1 1-12 0V8a2 2 0 0 1 2-2h1V5a3 3 0 0 1 3-3Zm-1 4h2V5a1 1 0 1 0-2 0v1Z"/></svg></div>
          <strong>Флешка не найдена</strong>
          <span>Вставь USB-накопитель — проверяю каждые 3 секунды</span>
        </div>

        <transition-group v-else name="list" tag="div" class="drives">
          <button
            v-for="d in drives"
            :key="d.device"
            class="drive-card"
            @click="pickDrive(d)"
          >
            <span class="drive-ico">
              <svg viewBox="0 0 24 24" class="ico-22"><path d="M12 2a3 3 0 0 1 3 3v1h1a2 2 0 0 1 2 2v4.09a6 6 0 1 1-12 0V8a2 2 0 0 1 2-2h1V5a3 3 0 0 1 3-3Zm-1 4h2V5a1 1 0 1 0-2 0v1Zm-2.5 5.5a1 1 0 1 0 0 2 1 1 0 0 0 0-2Zm3.5 0a1 1 0 1 0 0 2 1 1 0 0 0 0-2Z"/></svg>
            </span>
            <span class="drive-text">
              <strong>{{ d.label }}</strong>
              <small>
                {{ d.letter }}
                <span class="dot">·</span> {{ gb(d.size_bytes) }}
                <span class="dot">·</span> {{ d.device.replace('\\\\.\\', '') }}
              </small>
            </span>
            <span class="go">
              Выбрать
              <svg viewBox="0 0 24 24" class="ico-16"><path d="M9.7 6.3 8.3 7.7l4.3 4.3-4.3 4.3 1.4 1.4L15.4 12 9.7 6.3Z"/></svg>
            </span>
          </button>
        </transition-group>

        <div class="row-between">
          <p v-if="error" class="error">{{ error }}</p>
          <span v-else />
          <button class="btn btn-tonal btn-sm" :class="{ spin: refreshing }" @click="refreshDrives">
            <svg viewBox="0 0 24 24" class="ico-16"><path d="M12 4a8 8 0 0 1 7.4 5h-2.3A6 6 0 0 0 6.3 12H9l-3.5 3.5L2 12h2.3A8 8 0 0 1 12 4Zm5.7 4.5L21 12h-2.3A8 8 0 0 1 4.6 15h2.3A6 6 0 0 0 17.7 8.5Z" transform="rotate(180 12 12)"/></svg>
            Обновить
          </button>
        </div>
      </section>

      <!-- STEP 2: IMAGE SOURCE -->
      <section v-else-if="step === 'image'" key="image">
        <div class="hero">
          <h2>Откуда взять образ?</h2>
          <p>Флешка: <code>{{ selectedDrive?.label }} · {{ selectedDrive?.letter }}</code></p>
        </div>

        <div class="sources">
          <button class="source-card" @click="openDistroPicker">
            <span class="source-ico tone-a">
              <svg viewBox="0 0 24 24" class="ico-24"><path d="M22 4.3 19.7 2l-6 6-1.4-1.4 1.4-1.4-2.8-2.8-4.2 4.2 2.8 2.8L10.9 8l1.4 1.4-8.6 8.6a2 2 0 0 0 0 2.8l1.5 1.5a2 2 0 0 0 2.8 0L16.6 14l1.4 1.4-1.4 1.4 2.8 2.8 4.2-4.2-2.8-2.8-1.4 1.4-1.4-1.4 4-4Z"/></svg>
            </span>
            <span class="source-text">
              <strong>Собрать образ автоматически</strong>
              <small>Программа сама всё сделает: скачает Google recovery (7,7 ГБ), соберёт gbOS86 с boot-меню. ~30–60 минут. С Gemini-ключом ИИ сам разберёт любую ошибку.</small>
            </span>
          </button>

          <button class="source-card" @click="pickImage">
            <span class="source-ico tone-b">
              <svg viewBox="0 0 24 24" class="ico-24"><path d="M6 2h9l5 5v13a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2Zm8 1.5V8h4.5L14 3.5Z"/></svg>
            </span>
            <span class="source-text">
              <strong>Выбрать готовый файл</strong>
              <small>.img для записи сразу — или recovery.zip от Google: сборка пройдёт без скачивания 7,7 ГБ.</small>
            </span>
          </button>

          <button class="source-card" @click="checkReleases">
            <span class="source-ico tone-c">
              <svg viewBox="0 0 24 24" class="ico-24"><path d="M12 3a9 9 0 1 0 9 9 9 9 0 0 0-9-9Zm0 16a7 7 0 1 1 7-7 7 7 0 0 1-7 7Zm-1-11h2v2h-2Zm0 4h2v6h-2Z"/></svg>
            </span>
            <span class="source-text">
              <strong>Проверить релизы проекта</strong>
              <small>{{ releasesInfo || 'Поискать готовый .img в релизах gbos-x86 на GitHub.' }}</small>
            </span>
          </button>
        </div>

        <div class="hint-card">
          <div class="hint-text">
            <strong>Где скачать recovery.zip</strong>
            <span>
              Всем нужна модель <b>Googlebook (lapis)</b> — gbOS86 собран именно под эту сборку
              (последняя: <code>CL3B.260622.286.R2</code>), модель не зависит от процессора.
              Процессор влияет только на запуск: Intel 6-го поколения и новее — полная поддержка,
              AMD — экспериментально (софтверная графика).
            </span>
          </div>
          <button class="btn btn-tonal btn-sm" @click="openUrl('https://cros.tech/googlebook/lapis/')">
            Открыть cros.tech
          </button>
        </div>

        <div class="actions-center">
          <button class="btn btn-text" @click="step = 'drive'">Назад</button>
        </div>
      </section>

      <!-- STEP 2b: BUILD IN PROGRESS -->
      <section v-else-if="step === 'build'" key="build">
        <div class="hero">
          <h2>Собираю образ</h2>
          <p>{{ buildPhaseLabel }}</p>
        </div>

        <div class="terminal" ref="termRef">
          <div v-for="(l, i) in buildLog" :key="i" class="term-line">{{ l }}</div>
          <div v-if="buildPhase === 'prepare' || buildPhase === 'build'" class="term-line active">▍</div>
        </div>

        <div
          v-if="(buildPhase === 'prepare' || buildPhase === 'build') && quietSeconds >= 8"
          class="heartbeat"
        >
          <span class="hb-dot" /> Тишина {{ quietSeconds }} сек — идёт потоковая обработка образа, это нормально
        </div>

        <div v-if="buildPhase === 'error'" class="error center-text">{{ buildError }}</div>

        <div class="actions-center">
          <button
            v-if="buildPhase === 'prepare' || buildPhase === 'build'"
            class="btn btn-tonal"
            @click="cancelBuild"
          >Отменить</button>
          <template v-else>
            <button class="btn btn-tonal" @click="startBuild()">Попробовать снова</button>
            <button class="btn btn-filled" :disabled="agentBusy" @click="agentFixBuild">
              <svg viewBox="0 0 24 24" class="ico-18"><path d="M12 2l1.9 5.6L19.5 9.5l-5.6 1.9L12 17l-1.9-5.6L4.5 9.5l5.6-1.9L12 2Z"/></svg>
              {{ agentBusy ? 'ИИ чинит…' : 'Пусть ИИ сам починит' }}
            </button>
          </template>
        </div>

        <div v-if="aiAnswer" class="ai-panel">{{ aiAnswer }}</div>
      </section>

      <!-- STEP 3: CONFIRM -->
      <section v-else-if="step === 'confirm'" key="confirm">
        <div class="hero">
          <h2>Всё верно?</h2>
          <p>Последний шаг перед записью.</p>
        </div>

        <div class="sheet">
          <div class="row"><span>Флешка</span><strong>{{ selectedDrive?.label }} ({{ selectedDrive?.letter }})</strong></div>
          <div class="row"><span>Ёмкость</span><strong>{{ gb(selectedDrive?.size_bytes ?? 0) }}</strong></div>
          <div class="row"><span>Образ</span><strong class="ellipsis">{{ imagePath.split(/[\\/]/).pop() }}</strong></div>
          <div class="row"><span>Размер образа</span><strong>{{ gb(imageSize) }}</strong></div>
        </div>

        <p v-if="imageTooBig" class="error center-text">
          Образ больше флешки — нужен накопитель хотя бы на {{ gb(imageSize) }}.
        </p>

        <div class="warn-box">
          <svg viewBox="0 0 24 24" class="ico-20"><path d="M12 2 1 21h22L12 2Zm1 14h-2v2h2v-2Zm0-7h-2v5h2V9Z"/></svg>
          Всё содержимое флешки будет безвозвратно стёрто.
        </div>

        <div class="actions-between">
          <button class="btn btn-text" @click="step = 'image'">Назад</button>
          <button class="btn btn-filled btn-lg" @click="startFlash">Записать образ</button>
        </div>
      </section>

      <!-- STEP 4: FLASHING -->
      <section v-else-if="step === 'flashing'" key="flashing" class="center-card">
        <div class="ring-wrap">
          <svg class="ring" width="168" height="168" viewBox="0 0 128 128">
            <defs>
              <linearGradient id="ringGrad" x1="0" y1="0" x2="1" y2="1">
                <stop offset="0%" stop-color="#b69dff" />
                <stop offset="100%" stop-color="#6fdac2" />
              </linearGradient>
            </defs>
            <circle class="ring-bg" cx="64" cy="64" r="52" />
            <circle
              class="ring-fg" cx="64" cy="64" r="52"
              :stroke-dasharray="circumference" :stroke-dashoffset="dashOffset"
            />
          </svg>
          <div class="ring-label">
            <strong>{{ Math.round(progress * 100) }}<small>%</small></strong>
            <span v-if="speed > 0">{{ (speed / 1e6).toFixed(0) }} МБ/с</span>
          </div>
        </div>
        <h2 class="mt24">Пишу образ…</h2>
        <p class="muted center-text">Не вынимай флешку и не выключай компьютер.</p>
        <p v-if="flashError" class="error center-text">{{ flashError }}</p>
      </section>

      <!-- STEP 5: DONE -->
      <section v-else-if="step === 'done'" key="done" class="center-card">
        <div class="done-badge">
          <svg viewBox="0 0 24 24" class="ico-40"><path d="m9.55 17.05-4.6-4.6 1.42-1.4 3.18 3.17L17.4 6.4l1.42 1.42-9.27 9.24Z"/></svg>
        </div>
        <h2>Флешка готова!</h2>

        <div v-if="stick" class="sheet left stick-card">
          <div class="row">
            <span>Система</span>
            <strong class="left-text">Boot-меню уже внутри: Live-загрузка или установка на диск</strong>
          </div>
          <div class="row toggle-row">
            <span>Debug-режим<br><small class="muted">полные логи в gbos/logs на флешке</small></span>
            <button class="switch" :class="{ on: stickDebug }" @click="stickDebug = !stickDebug; toggleDebug()">
              <span class="knob" />
            </button>
          </div>
        </div>

        <div class="sheet left">
          <div class="row"><span>1</span><span class="left-text">Выключи ноутбук, на который ставишь систему</span></div>
          <div class="row"><span>2</span><span class="left-text">Вставь флешку и включи, открой boot-меню (F12 / F8 / Esc)</span></div>
          <div class="row"><span>3</span><span class="left-text">Отключи Secure Boot в BIOS, если загрузка не пойдёт</span></div>
        </div>
        <button class="btn btn-filled btn-lg mt8" @click="restart">Записать ещё одну</button>
      </section>
    </transition>

    <!-- SETTINGS MODAL -->
    <transition name="fade">
      <div v-if="settingsOpen" class="overlay" @click.self="settingsOpen = false">
        <div class="modal">
          <h3>ИИ-помощник</h3>
          <p class="muted">
            Помогает разбирать ошибки сборки. Подойдёт бесплатный ключ Gemini из Google AI Studio
            или любой OpenAI-совместимый endpoint (OpenAI, прокси, Ollama, LM Studio).
            Всё хранится только на этом компьютере.
          </p>

          <div class="provider-tabs">
            <button
              class="provider-tab"
              :class="{ active: aiProvider === 'gemini' }"
              @click="setProvider('gemini')"
            >Google Gemini</button>
            <button
              class="provider-tab"
              :class="{ active: aiProvider === 'openai' }"
              @click="setProvider('openai')"
            >OpenAI-совместимый</button>
          </div>

          <label class="field-label">Адрес сервера</label>
          <input v-model="baseUrlInput" class="text-field" type="text" spellcheck="false" />

          <label class="field-label">Модель</label>
          <input v-model="modelInput" class="text-field" type="text" spellcheck="false" />

          <label class="field-label">API-ключ {{ aiProvider === 'openai' ? '(если нужен)' : '' }}</label>
          <input v-model="keyInput" class="text-field" type="password" placeholder="Вставь ключ…" spellcheck="false" />

          <div class="modal-actions">
            <a
              v-if="aiProvider === 'gemini'"
              class="btn btn-text"
              href="https://aistudio.google.com/apikey"
              target="_blank"
              rel="noreferrer"
            >Получить ключ бесплатно</a>
            <span v-else />
            <button class="btn btn-filled" @click="saveKey">Сохранить</button>
          </div>
        </div>
      </div>
    </transition>
    <!-- DISTRO PICKER MODAL -->
    <transition name="fade">
      <div v-if="distroPickerOpen" class="overlay" @click.self="distroPickerOpen = false">
        <div class="modal">
          <h3>Где собирать образ?</h3>
          <p class="muted">
            Сборке нужна Linux-среда. Выбери WSL-дистрибутив — программа сама поставит в него
            Docker и всё остальное. Ничего из твоих файлов она не трогает.
          </p>
          <div class="distro-list">
            <button
              v-for="d in distros"
              :key="d"
              class="distro-item"
              :class="{ selected: chosenDistro === d }"
              @click="chosenDistro = d"
            >
              <svg viewBox="0 0 24 24" class="ico-16"><path d="M12 2a10 10 0 1 0 10 10A10 10 0 0 0 12 2Zm0 18a8 8 0 1 1 8-8 8 8 0 0 1-8 8Zm0-14a6 6 0 1 0 6 6 6 6 0 0 0-6-6Zm0 10a4 4 0 1 1 4-4 4 4 0 0 1-4 4Z"/></svg>
              {{ d }}
            </button>
          </div>
          <div class="modal-actions">
            <button class="btn btn-text" @click="installNewDistro">+ Свой новый Ubuntu</button>
            <button class="btn btn-filled" :disabled="!chosenDistro" @click="confirmDistro">
              Собрать
            </button>
          </div>
        </div>
      </div>
    </transition>
    <!-- AI AGENT PANEL -->
    <transition name="fade">
      <div v-if="agentOpen" class="overlay" @click.self="agentOpen = false">
        <div class="modal agent-modal">
          <div class="agent-head">
            <h3>ИИ-агент</h3>
            <div class="agent-head-btns">
              <button class="icon-btn" title="Сессии" @click="showAgentSessions = !showAgentSessions; refreshAgentSessions()">
                <svg viewBox="0 0 24 24" class="ico-16"><path d="M4 6h16v2H4V6Zm0 5h16v2H4v-2Zm0 5h10v2H4v-2Z"/></svg>
              </button>
              <button class="icon-btn" title="Новая сессия" @click="newAgentSession">
                <svg viewBox="0 0 24 24" class="ico-16"><path d="M19 13h-6v6h-2v-6H5v-2h6V5h2v6h6v2Z"/></svg>
              </button>
              <button class="icon-btn" @click="agentOpen = false">
                <svg viewBox="0 0 24 24" class="ico-16"><path d="M19 6.4 17.6 5 12 10.6 6.4 5 5 6.4 10.6 12 5 17.6 6.4 19 12 13.4 17.6 19 19 17.6 13.4 12 19 6.4Z"/></svg>
              </button>
            </div>
          </div>
          <p class="muted">
            Агент сам выполняет команды в WSL, читает и правит файлы — до 10 шагов.
            Опасные команды заблокированы. Сессии сохраняются автоматически.
          </p>

          <div v-if="showAgentSessions" class="agent-sessions">
            <div
              v-for="s in agentSessions"
              :key="s.id"
              class="agent-session-row"
              :class="{ current: s.id === agentSessionId }"
              @click="loadAgentSession(s.id)"
            >
              <span class="as-title">{{ s.title }}</span>
              <button class="as-del" title="Удалить" @click.stop="deleteAgentSession(s.id)">✕</button>
            </div>
            <div v-if="agentSessions.length === 0" class="muted" style="padding: 6px 2px">
              Пока нет сохранённых сессий
            </div>
          </div>
          <div class="agent-log">
            <div
              v-for="(m, i) in agentMsgs"
              :key="i"
              class="agent-msg"
              :class="m.role"
            >{{ m.text }}</div>
            <div v-if="agentBusy" class="agent-msg action typing">агент работает…</div>
          </div>
          <div class="agent-input-row">
            <template v-if="agentBusy">
              <button class="btn btn-tonal stop-btn" @click="agentStopRequested = true">
                <svg viewBox="0 0 24 24" class="ico-16"><path d="M6 6h12v12H6V6Z"/></svg>
                Стоп
              </button>
            </template>
            <template v-else>
              <input
                v-model="agentInput"
                class="text-field"
                placeholder="Попроси агента: «собери образ» / «включи debug на флешке»…"
                spellcheck="false"
                @keydown.enter="agentSend"
              />
              <button class="btn btn-filled" :disabled="!agentInput.trim()" @click="agentSend">
                →
              </button>
            </template>
          </div>
        </div>
      </div>
    </transition>
  </main>
</template>

<style>
:root {
  --p: #b69dff;
  --on-p: #3f1d80;
  --p-soft: rgba(182, 157, 255, 0.14);
  --s0: #100f14;
  --s1: #1b191f;
  --s2: #232028;
  --s3: #2c2932;
  --on: #e8e1ee;
  --on-var: #c9c2d3;
  --outline: rgba(255, 255, 255, 0.07);
  --err: #ffb4ab;
  --ok: #9cdcc4;
  --spring: cubic-bezier(0.34, 1.3, 0.64, 1);
}

* { box-sizing: border-box; }

html, body { height: 100%; }

body {
  margin: 0;
  font-family: 'Segoe UI Variable Display', 'Segoe UI', system-ui, sans-serif;
  background: var(--s0);
  color: var(--on);
  user-select: none;
  overflow-x: hidden;
}

.screen {
  position: relative;
  max-width: 680px;
  margin: 0 auto;
  padding: 20px 20px 44px;
  min-height: 100vh;
}

.glow {
  position: fixed; border-radius: 50%; filter: blur(90px); pointer-events: none; z-index: 0;
}
.glow-a { width: 420px; height: 420px; right: -140px; top: -160px; background: rgba(182, 157, 255, 0.13); }
.glow-b { width: 380px; height: 380px; left: -160px; bottom: -180px; background: rgba(111, 218, 194, 0.09); }

header.top, .stepper, section { position: relative; z-index: 1; }

.top { display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-bottom: 18px; flex-wrap: wrap; }
.brand { display: flex; align-items: center; gap: 13px; }
.brand-mark {
  width: 46px; height: 46px; border-radius: 17px; display: grid; place-items: center;
  background: linear-gradient(135deg, var(--p), #6fdac2);
  box-shadow: 0 4px 18px rgba(182, 157, 255, 0.35);
}
.brand-mark .ico { width: 24px; height: 24px; fill: #221a33; }
.brand h1 { margin: 0; font-size: 19px; font-weight: 650; letter-spacing: -0.02em; }
.brand p { margin: 0; font-size: 12px; color: var(--on-var); }

.chip {
  display: inline-flex; align-items: center; gap: 7px;
  border: none; border-radius: 999px; padding: 9px 16px; font-size: 13px; font-weight: 500;
  cursor: pointer; transition: transform 0.15s var(--spring), filter 0.2s;
  font-family: inherit;
}
.chip:hover { transform: translateY(-1px); filter: brightness(1.1); }
.chip-ok { color: var(--ok); background: rgba(156, 220, 196, 0.1); cursor: default; }
.chip-ok:hover { transform: none; filter: none; }
.chip-warn { color: #ffd9cf; background: rgba(255, 180, 171, 0.12); }

.ico { width: 20px; height: 20px; fill: currentColor; }
.ico-14 { width: 14px; height: 14px; fill: currentColor; }
.ico-16 { width: 16px; height: 16px; fill: currentColor; }
.ico-18 { width: 18px; height: 18px; fill: currentColor; }
.ico-20 { width: 20px; height: 20px; fill: currentColor; flex: none; }
.ico-22 { width: 22px; height: 22px; fill: currentColor; }
.ico-26 { width: 26px; height: 26px; fill: currentColor; }
.ico-28 { width: 28px; height: 28px; fill: currentColor; }
.ico-40 { width: 40px; height: 40px; fill: currentColor; }

/* Stepper */
.stepper { display: flex; align-items: center; gap: 8px; margin-bottom: 22px; }
.step-pill {
  display: inline-flex; align-items: center; gap: 6px;
  border-radius: 999px; padding: 7px 14px; font-size: 12.5px; font-weight: 550;
  background: var(--s1); color: var(--on-var); border: 1px solid var(--outline);
  transition: all 0.3s var(--spring);
}
.step-pill.active { background: var(--p-soft); color: var(--p); border-color: rgba(182, 157, 255, 0.4); }
.step-pill.done { color: var(--ok); }
.step-line { flex: 1; height: 1px; background: var(--s3); transition: background 0.3s; }
.step-line.done { background: rgba(156, 220, 196, 0.4); }

/* Hero */
.hero { margin-bottom: 18px; }
.hero h2 { margin: 0 0 5px; font-size: 34px; font-weight: 700; letter-spacing: -0.035em; line-height: 1.05; }
.hero p { margin: 0; color: var(--on-var); font-size: 14.5px; line-height: 1.55; }
.hero code {
  background: var(--s2); border-radius: 7px; padding: 1px 7px; font-size: 13px;
}

/* Drive cards */
.drives { display: flex; flex-direction: column; gap: 10px; }
.drive-card {
  display: flex; align-items: center; gap: 15px; width: 100%; text-align: left;
  background: var(--s1); color: var(--on);
  border: 1px solid var(--outline); border-radius: 24px;
  padding: 15px 18px; cursor: pointer; font-family: inherit;
  transition: background 0.2s, transform 0.2s var(--spring), border-color 0.2s, box-shadow 0.2s;
}
.drive-card:hover {
  background: var(--s2); transform: translateY(-2px);
  border-color: rgba(182, 157, 255, 0.35);
  box-shadow: 0 8px 24px rgba(0, 0, 0, 0.3);
}
.drive-card:active { transform: scale(0.985); }
.drive-ico {
  width: 46px; height: 46px; border-radius: 16px; display: grid; place-items: center;
  background: var(--p-soft); color: var(--p); flex: none;
  transition: transform 0.25s var(--spring);
}
.drive-card:hover .drive-ico { transform: rotate(-6deg) scale(1.06); }
.drive-ico.big { width: 56px; height: 56px; border-radius: 19px; }
.drive-text { display: flex; flex-direction: column; gap: 3px; min-width: 0; flex: 1; }
.drive-text strong { font-size: 15.5px; font-weight: 600; }
.drive-text small { color: var(--on-var); font-size: 12.5px; display: flex; align-items: center; gap: 6px; }
.dot { opacity: 0.5; }
.go {
  display: inline-flex; align-items: center; gap: 4px;
  font-size: 13px; font-weight: 550; color: var(--p);
  opacity: 0; transform: translateX(-6px);
  transition: opacity 0.2s, transform 0.25s var(--spring);
}
.drive-card:hover .go { opacity: 1; transform: translateX(0); }

/* Empty state */
.empty {
  display: flex; flex-direction: column; align-items: center; gap: 9px;
  padding: 44px 20px; border-radius: 26px; text-align: center;
  border: 1.5px dashed rgba(255, 255, 255, 0.14); color: var(--on-var); font-size: 14px;
}
.empty strong { color: var(--on); font-size: 16px; }
.empty span { max-width: 340px; line-height: 1.5; }
.empty-ico { color: var(--p); animation: bob 2.2s ease-in-out infinite; }
@keyframes bob {
  0%, 100% { transform: translateY(0) scale(1); }
  50% { transform: translateY(-7px) scale(1.05); }
}
.pulse .empty-ico { filter: drop-shadow(0 0 14px rgba(182, 157, 255, 0.45)); }

/* Buttons */
.btn {
  display: inline-flex; align-items: center; justify-content: center; gap: 9px;
  border: none; border-radius: 999px; padding: 12px 24px;
  font-size: 14.5px; font-weight: 550; cursor: pointer; font-family: inherit;
  transition: transform 0.18s var(--spring), filter 0.2s, background 0.2s, box-shadow 0.2s;
}
.btn:hover { filter: brightness(1.09); }
.btn:active { transform: scale(0.96); }
.btn-filled {
  background: linear-gradient(135deg, var(--p), #9d8bf0); color: #221a33;
  box-shadow: 0 4px 16px rgba(182, 157, 255, 0.28);
}
.btn-tonal { background: var(--s2); color: var(--on); }
.btn-text { background: transparent; color: var(--p); }
.btn-lg { padding: 15px 32px; font-size: 15.5px; }
.btn-sm { padding: 9px 18px; font-size: 13px; }
.spin .ico-16 { animation: rot 0.7s linear infinite; }
@keyframes rot { to { transform: rotate(360deg); } }

.row-between { display: flex; justify-content: space-between; align-items: center; margin-top: 14px; min-height: 36px; }
.actions-center { display: flex; flex-direction: column; align-items: center; gap: 8px; margin-top: 20px; }
.actions-between { display: flex; justify-content: space-between; align-items: center; margin-top: 18px; }

/* Summary sheet */
.sheet { border-radius: 22px; overflow: hidden; border: 1px solid var(--outline); margin: 16px 0; }
.sheet.left .row { justify-content: flex-start; gap: 14px; }
.sheet.left span:first-child {
  color: var(--p); font-weight: 650; flex: none;
  width: 26px; height: 26px; border-radius: 50%; background: var(--p-soft);
  display: grid; place-items: center; font-size: 12.5px;
}
.row {
  display: flex; justify-content: space-between; align-items: center; gap: 14px;
  padding: 13px 18px; font-size: 14px; background: var(--s1);
}
.row:nth-child(even) { background: var(--s2); }
.row span { color: var(--on-var); }
.left-text { color: var(--on); text-align: left; line-height: 1.4; }
.ellipsis { max-width: 260px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }

.warn-box {
  display: flex; align-items: center; gap: 12px;
  border-radius: 20px; padding: 14px 18px; font-size: 13.5px; line-height: 1.45;
  background: rgba(255, 180, 171, 0.1); color: #ffd9cf; margin: 14px 0;
}

/* Progress */
.center-card { display: flex; flex-direction: column; align-items: center; padding-top: 26px; }
.center-text { text-align: center; }
.mt24 { margin: 22px 0 6px; }
.mt8 { margin-top: 8px; }
.ring-wrap { position: relative; width: 168px; height: 168px; }
.ring { transform: rotate(-90deg); }
.ring-bg { fill: none; stroke: var(--s3); stroke-width: 9; }
.ring-fg {
  fill: none; stroke: url(#ringGrad); stroke-width: 9; stroke-linecap: round;
  transition: stroke-dashoffset 0.35s ease;
}
.ring-label {
  position: absolute; inset: 0; display: flex; flex-direction: column;
  align-items: center; justify-content: center; gap: 2px;
}
.ring-label strong { font-size: 34px; font-weight: 700; letter-spacing: -0.03em; }
.ring-label small { font-size: 17px; font-weight: 500; opacity: 0.7; }
.ring-label span { font-size: 12.5px; color: var(--on-var); }

/* Done */
.done-badge {
  width: 84px; height: 84px; border-radius: 50%; display: grid; place-items: center;
  background: linear-gradient(135deg, var(--p), #6fdac2); color: #221a33;
  box-shadow: 0 10px 34px rgba(182, 157, 255, 0.4);
  animation: pop 0.5s var(--spring);
  margin-bottom: 14px;
}
@keyframes pop {
  0% { transform: scale(0.3); opacity: 0; }
  100% { transform: scale(1); opacity: 1; }
}

.error { color: var(--err); font-size: 13.5px; margin: 8px 0; }
.muted { color: var(--on-var); }

/* Source cards */
.sources { display: flex; flex-direction: column; gap: 10px; }
.source-card {
  display: flex; align-items: center; gap: 15px; width: 100%; text-align: left;
  background: var(--s1); color: var(--on);
  border: 1px solid var(--outline); border-radius: 24px;
  padding: 16px 18px; cursor: pointer; font-family: inherit;
  transition: background 0.2s, transform 0.2s var(--spring), border-color 0.2s, box-shadow 0.2s;
}
.source-card:hover {
  background: var(--s2); transform: translateY(-2px);
  border-color: rgba(182, 157, 255, 0.35);
  box-shadow: 0 8px 24px rgba(0, 0, 0, 0.3);
}
.source-card:active { transform: scale(0.985); }
.source-ico {
  width: 50px; height: 50px; border-radius: 17px; display: grid; place-items: center; flex: none;
  transition: transform 0.25s var(--spring);
}
.source-card:hover .source-ico { transform: rotate(-6deg) scale(1.06); }
.tone-a { background: var(--p-soft); color: var(--p); }
.tone-b { background: rgba(111, 218, 194, 0.12); color: #6fdac2; }
.tone-c { background: rgba(255, 213, 128, 0.12); color: #ffd580; }
.source-text { display: flex; flex-direction: column; gap: 4px; }
.source-text strong { font-size: 15.5px; font-weight: 600; }
.source-text small { color: var(--on-var); font-size: 12.5px; line-height: 1.45; }

.hint-card {
  display: flex; align-items: center; justify-content: space-between; gap: 14px;
  background: rgba(255, 213, 128, 0.07); border: 1px solid rgba(255, 213, 128, 0.25);
  border-radius: 20px; padding: 14px 16px; margin-top: 14px;
}
.hint-text { display: flex; flex-direction: column; gap: 4px; }
.hint-text strong { font-size: 14px; }
.hint-text span { font-size: 12.5px; color: var(--on-var); line-height: 1.5; }
.hint-text code {
  background: var(--s2); border-radius: 6px; padding: 0 6px; font-size: 11.5px; color: var(--on);
}
.hint-card .btn { flex: none; }

/* Terminal */
.terminal {
  background: #0b0a0e; border: 1px solid var(--outline); border-radius: 20px;
  height: 280px; overflow-y: auto; padding: 14px 16px; margin: 14px 0;
  font-family: 'Cascadia Mono', 'Consolas', monospace; font-size: 12px; line-height: 1.55;
  color: #9cdcc4; user-select: text;
}
.term-line { white-space: pre-wrap; word-break: break-all; }
.term-line.active { animation: blink 1s steps(2) infinite; color: var(--p); }
@keyframes blink { 50% { opacity: 0; } }

.heartbeat {
  display: flex; align-items: center; gap: 9px;
  color: var(--on-var); font-size: 12.5px; margin: 6px 0;
}
.hb-dot {
  width: 9px; height: 9px; border-radius: 50%; background: #6fdac2;
  animation: hb 1.4s ease-in-out infinite; flex: none;
}
@keyframes hb { 50% { transform: scale(1.5); opacity: 0.5; } }

.session-banner {
  display: flex; align-items: center; gap: 8px;
  background: var(--p-soft); color: var(--p);
  border: 1px solid rgba(182, 157, 255, 0.35); border-radius: 14px;
  padding: 9px 14px; font-size: 13px; margin-bottom: 12px;
}

/* AI answer */
.ai-panel {
  background: var(--s1); border: 1px solid rgba(182, 157, 255, 0.3); border-radius: 20px;
  padding: 16px 18px; margin-top: 12px; font-size: 13.5px; line-height: 1.6;
  white-space: pre-wrap; user-select: text; max-height: 320px; overflow-y: auto;
}

/* Settings modal */
.overlay {
  position: fixed; inset: 0; background: rgba(0, 0, 0, 0.55); z-index: 50;
  display: grid; place-items: center; backdrop-filter: blur(6px);
}
.modal {
  width: min(440px, calc(100vw - 40px));
  background: var(--s2); border: 1px solid var(--outline); border-radius: 28px;
  padding: 24px; box-shadow: 0 24px 60px rgba(0, 0, 0, 0.5);
}
.modal h3 { margin: 0 0 6px; font-size: 19px; }
.modal p { margin: 0 0 14px; font-size: 13px; line-height: 1.55; }
.text-field {
  width: 100%; box-sizing: border-box; background: var(--s1); color: var(--on);
  border: 1px solid var(--outline); border-radius: 14px; padding: 12px 14px;
  font-size: 14px; font-family: inherit; outline: none;
  transition: border-color 0.2s;
}
.text-field:focus { border-color: var(--p); }
.modal-actions { display: flex; justify-content: space-between; align-items: center; margin-top: 14px; }

.provider-tabs { display: flex; gap: 8px; margin-bottom: 14px; }
.provider-tab {
  flex: 1; border: 1px solid var(--outline); background: var(--s1); color: var(--on-var);
  border-radius: 999px; padding: 9px 0; font-size: 13px; font-weight: 550; font-family: inherit;
  cursor: pointer; transition: all 0.2s;
}
.provider-tab.active { background: var(--p-soft); color: var(--p); border-color: rgba(182, 157, 255, 0.4); }
.field-label { display: block; font-size: 12px; color: var(--on-var); margin: 10px 0 5px; }

.distro-list { display: flex; flex-direction: column; gap: 8px; margin: 4px 0; }
.distro-item {
  display: flex; align-items: center; gap: 10px;
  background: var(--s1); color: var(--on); border: 1px solid var(--outline);
  border-radius: 14px; padding: 11px 14px; font-size: 14px; font-family: inherit;
  cursor: pointer; text-align: left;
  transition: border-color 0.2s, background 0.2s;
}
.distro-item:hover { background: var(--s2); }
.distro-item.selected { border-color: var(--p); background: var(--p-soft); }
.distro-item .ico-16 { color: var(--p); }

.icon-btn {
  width: 40px; height: 40px; border-radius: 13px; border: 1px solid var(--outline);
  background: var(--s1); color: var(--on-var); cursor: pointer; display: grid; place-items: center;
  transition: background 0.2s, transform 0.2s var(--spring), color 0.2s;
}
.icon-btn:hover { background: var(--s2); color: var(--on); transform: rotate(30deg); }

/* Switch */
.toggle-row small { font-weight: 400; }
.switch {
  width: 52px; height: 30px; border-radius: 999px; border: none; cursor: pointer;
  background: var(--s3); position: relative; transition: background 0.25s; flex: none;
}
.switch .knob {
  position: absolute; top: 4px; left: 4px; width: 22px; height: 22px; border-radius: 50%;
  background: var(--on-var); transition: transform 0.25s var(--spring), background 0.25s;
}
.switch.on { background: var(--p); }
.switch.on .knob { transform: translateX(22px); background: #221a33; }
.stick-card { margin-top: 14px; }

.fade-enter-active, .fade-leave-active { transition: opacity 0.2s ease; }
.fade-enter-from, .fade-leave-to { opacity: 0; }

/* AI agent panel */
.agent-modal { width: min(560px, calc(100vw - 40px)); display: flex; flex-direction: column; }
.agent-head { display: flex; align-items: center; justify-content: space-between; }
.agent-head h3 { margin: 0; }
.agent-head-btns { display: flex; gap: 6px; }

.agent-sessions { display: flex; flex-direction: column; gap: 6px; margin-bottom: 10px; }
.agent-session-row {
  display: flex; align-items: center; justify-content: space-between; gap: 10px;
  background: var(--s1); border: 1px solid var(--outline); border-radius: 12px;
  padding: 8px 12px; font-size: 13px; cursor: pointer; color: var(--on);
}
.agent-session-row:hover { background: var(--s2); }
.agent-session-row.current { border-color: rgba(182, 157, 255, 0.4); }
.as-title { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.as-del { border: none; background: none; color: var(--on-var); cursor: pointer; font-size: 13px; }
.as-del:hover { color: var(--err); }
.agent-log {
  height: 320px; overflow-y: auto; display: flex; flex-direction: column; gap: 8px;
  background: #0b0a0e; border-radius: 16px; padding: 12px; margin: 12px 0;
  font-family: 'Cascadia Mono', 'Consolas', monospace; font-size: 12px; line-height: 1.5;
}
.agent-msg {
  padding: 8px 11px; border-radius: 12px; white-space: pre-wrap; word-break: break-word;
  user-select: text; max-width: 92%;
  flex: 0 0 auto; /* flex column must not squash long outputs into slivers */
  overflow-y: visible;
}
.agent-msg.user { align-self: flex-end; background: var(--p-soft); color: var(--on); }
.agent-msg.assistant { align-self: flex-start; background: var(--s2); color: var(--on); }
.agent-msg.action { align-self: flex-start; background: rgba(111, 218, 194, 0.1); color: #6fdac2; }
.agent-msg.result { align-self: flex-start; background: var(--s1); color: var(--on-var); }
.agent-msg.summary { align-self: flex-start; background: rgba(156, 220, 196, 0.12); color: var(--ok); }
.agent-msg.error { align-self: flex-start; background: rgba(255, 180, 171, 0.12); color: var(--err); }
.agent-msg.typing { animation: blink 1.2s steps(2) infinite; }
.agent-input-row { display: flex; gap: 8px; align-items: stretch; }
.agent-input-row .text-field { flex: 1; }
.stop-btn { flex: 1; color: var(--err); }

/* Transitions */
.page-enter-active { transition: opacity 0.3s ease, transform 0.35s var(--spring); }
.page-leave-active { transition: opacity 0.16s ease, transform 0.16s ease; }
.page-enter-from { opacity: 0; transform: translateY(14px) scale(0.99); }
.page-leave-to { opacity: 0; transform: translateY(-8px); }

.list-enter-active { transition: all 0.4s var(--spring); }
.list-enter-from { opacity: 0; transform: translateY(12px); }
</style>
