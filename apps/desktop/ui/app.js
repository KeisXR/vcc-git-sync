const message = document.querySelector("#message");
const projects = document.querySelector("#projects");
const tray = document.querySelector("#tray");

function tauriInvoke(command, args) {
  const bridge = window.__TAURI__;
  if (!bridge || !bridge.core || !bridge.core.invoke) {
    throw new Error("画面の機能を読み込めませんでした。");
  }
  return bridge.core.invoke(command, args);
}

function scope() {
  return {
    config: document.querySelector("#config").value,
    root: document.querySelector("#root").value,
  };
}

function showError(error) {
  message.textContent = String(error);
}

function registryOf(payload) {
  return payload.registry || payload;
}

let lastRegistry = null;
let lastSyncStates = new Map();
const busyRefreshedFor = new Map();
let projectsRefreshing = false;

function isBusyRow(project) {
  return Boolean(
    (project.enabled && !project.can_disable) ||
      (project.switch_reason && project.switch_reason.includes("途中")),
  );
}

function renderProjects(report) {
  lastRegistry = report;
  for (const project of report.projects || []) {
    if (!isBusyRow(project)) {
      busyRefreshedFor.delete(project.path);
    }
  }
  projects.replaceChildren();
  for (const project of report.projects || []) {
    const item = document.createElement("li");
    item.className = "project";
    const title = document.createElement("h2");
    title.textContent = project.name;
    const tag = document.createElement("span");
    tag.className = "tag";
    tag.textContent = project.list_label;
    title.append(tag);
    const path = document.createElement("p");
    path.className = "path";
    path.textContent = `${project.source_label}  ${project.path}`;
    const reason = document.createElement("p");
    reason.className = "reason";
    reason.textContent = project.switch_reason;
    item.append(title, path, reason);
    if (project.switch_enabled) {
      item.append(actionButton("オンにする", () => switchOn(project.path)));
    }
    if (project.onboard === "onboard") {
      item.append(actionButton("取り込む…", () => openOnboard(project.path)));
    } else if (project.onboard === "copy") {
      if (project.in_place) {
        item.append(actionButton("この場所で同期を始める…", () => openOnboard(project.path, null, false, true)));
      }
      item.append(actionButton("コピーを作って取り込む…", () => openOnboard(project.path)));
    } else if (project.onboard === "retry") {
      item.append(actionButton("続きから取り込む…", () => openOnboard(project.path)));
      item.append(actionButton("取り込みをやめる", () => abandonOnboard(project.path), true));
    }
    if (project.can_disable) {
      item.append(actionButton("オフにする", () => switchOff(project.path, "ask"), true));
    }
    if (project.can_relocate) {
      item.append(relocateField(project.path));
    }
    if (project.can_remove) {
      item.append(actionButton("設定から外す", () => change("project_remove", project.path), true));
    }
    projects.append(item);
  }
  if ((report.projects || []).length === 0) {
    const empty = document.createElement("li");
    empty.className = "note";
    empty.textContent = "プロジェクトはありません。手動追加するか、一覧の場所を確認してください。";
    projects.append(empty);
  }
}

function render(report) {
  tray.textContent = `${report.tray.label}。${report.tray.detail}`;
  const warnings = (report.warnings || []).map((warning) => `注意: ${warning}`);
  message.textContent = [report.message, ...warnings].filter(Boolean).join("\n");
  renderProjects(report);
}

function actionButton(label, onClick, secondary) {
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = label;
  if (secondary) {
    button.className = "secondary";
  }
  button.addEventListener("click", () => {
    button.disabled = true;
    Promise.resolve(onClick()).finally(() => {
      button.disabled = false;
    });
  });
  return button;
}

async function change(command, path) {
  message.textContent = "";
  try {
    const payload = await tauriInvoke(command, { path, ...scope() });
    render(registryOf(payload));
    if (payload.message) {
      message.textContent = `${payload.message}\n${message.textContent}`;
    }
  } catch (error) {
    showError(error);
  }
}

async function reload() {
  message.textContent = "";
  try {
    render(registryOf(await tauriInvoke("project_list", scope())));
  } catch (error) {
    showError(error);
  }
}

function listen() {
  const bridge = window.__TAURI__;
  if (!bridge || !bridge.event || !bridge.event.listen) {
    return;
  }
  bridge.event.listen("registry-changed", (event) => {
    const payload = event.payload;
    render(registryOf(payload));
    if (payload && payload.message && payload.registry) {
      message.textContent = `${payload.message}\n${message.textContent}`;
    }
  });
  bridge.event.listen("registry-error", (event) => {
    showError(event.payload);
  });
}

document.querySelector("#reload").addEventListener("click", reload);
document.querySelector("#add").addEventListener("click", async () => {
  const path = document.querySelector("#manual").value.trim();
  if (!path) {
    showError("フォルダのパスを入力してください。");
    return;
  }
  await change("project_add", path);
});

// ---- M3b: sync state, notices, conflict screen, settings, token ----

const KIND_LABEL = {
  conflict: "競合",
  lock: "ロック",
  offline: "オフライン",
  error: "エラー",
  "peer-conflict": "相手の競合",
};
const STATE_LABEL = {
  starting: "確認中",
  idle: "同期済み",
  waiting: "保存が落ち着くまで待機中",
  "unity-running": "Unity 起動中（待機）",
  "paused-conflict": "競合（選択が必要）",
  "paused-open-unsynced": "要対応（同期の途中で Unity が開かれました）",
  "paused-missing": "一時停止（フォルダなし）",
  "unity-crash-suspected": "要確認（Unity の異常終了の疑い）",
  offline: "オフライン",
  locked: "ロック待ち",
  "waiting-launch": "起動待ち（ほかのPCの終了を待っています）",
  error: "エラー",
};

function el(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (className) node.className = className;
  return node;
}

function hasActiveRelocateInput() {
  return projects.querySelectorAll("input").some((node) => Boolean(node.value && node.value.trim()));
}

function isSwitchBlockingState(state) {
  return state === "starting" || state === "unity-running" || state === "paused-missing";
}

function maybeRefreshProjects(snap) {
  let need = false;
  const nextStates = new Map();
  for (const project of snap.projects || []) {
    nextStates.set(project.path, project.state);
    const prev = lastSyncStates.get(project.path);
    if (
      prev !== undefined &&
      prev !== project.state &&
      (isSwitchBlockingState(prev) || isSwitchBlockingState(project.state))
    ) {
      need = true;
    }
  }
  lastSyncStates = nextStates;
  if (lastRegistry) {
    for (const row of lastRegistry.projects || []) {
      if (!isBusyRow(row)) continue;
      const state = nextStates.get(row.path);
      if (state && state !== "starting" && state !== "unity-running" && busyRefreshedFor.get(row.path) !== state) {
        busyRefreshedFor.set(row.path, state);
        need = true;
      }
    }
  }
  if (need) {
    void refreshProjects();
  }
}

async function refreshProjects() {
  if (projectsRefreshing || hasActiveRelocateInput()) return;
  projectsRefreshing = true;
  try {
    const report = registryOf(await tauriInvoke("project_list", scope()));
    if (!hasActiveRelocateInput()) {
      renderProjects(report);
    }
  } catch (_) {
    // Keep the current list and status message on a background refresh error.
  } finally {
    projectsRefreshing = false;
  }
}

function renderSync(snap) {
  if (!snap) return;
  lastSnap = snap;
  tray.textContent = `${snap.label}。${snap.detail}`;
  const list = document.querySelector("#sync-states");
  list.replaceChildren();
  for (const project of snap.projects) {
    const item = el("li", undefined, "project");
    const title = el("h2", project.name);
    title.append(el("span", STATE_LABEL[project.state] || project.state, "tag"));
    item.append(title, el("p", project.path, "path"));
    if (project.message) item.append(el("p", project.message, "reason"));
    if (project.unity_process_check === "unavailable") {
      item.append(el("p", "プロセス確認は使えません（lockfile で判定中）", "reason"));
    }
    if (project.state === "paused-conflict") {
      const loading = conflictLoading === project.path;
      if (loading) item.append(el("p", CONFLICT_LOADING, "reason"));
      const button = actionButton("競合を解決する", () => openConflict(project.path));
      button.disabled = loading;
      item.append(button);
    }
    appendRowActions(item, project);
    list.append(item);
  }
  if (snap.projects.length === 0) {
    list.append(el("li", "同期がオンのプロジェクトはありません。", "note"));
  }
  const notices = document.querySelector("#notices");
  notices.replaceChildren();
  for (const entry of [...snap.notices].reverse()) {
    const item = el("li", undefined, "project");
    const title = el("h2", `${entry.project}：${entry.title}`);
    title.append(el("span", KIND_LABEL[entry.kind] || entry.kind, "tag"));
    item.append(title, el("p", entry.message, "reason"), el("p", formatLocalTime(entry.at), "path"));
    notices.append(item);
  }
  if (snap.notices.length === 0) {
    notices.append(el("li", "通知はありません。", "note"));
  }
  maybeRefreshProjects(snap);
}

async function refreshSync() {
  try {
    renderSync(await tauriInvoke("sync_status"));
  } catch (error) {
    showError(error);
  }
}

function shortCommit(commit) {
  return (commit || "").slice(0, 8);
}

function formatSize(size) {
  if (size === null || size === undefined) return "—";
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
  return `${(size / 1024 / 1024).toFixed(1)} MB`;
}

function formatLocalTime(value) {
  if (!value) return "—";
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return "—";
  return date.toLocaleString("ja-JP", {
    year: "numeric", month: "2-digit", day: "2-digit",
    hour: "2-digit", minute: "2-digit", second: "2-digit",
    hour12: false, timeZoneName: "short",
  });
}

function sideCell(change, label) {
  const cell = el("td");
  if (!change) {
    cell.textContent = `${label}：変更なし`;
    return cell;
  }
  cell.append(
    el("div", `${label}：${change.host}`, "side-host"),
    el("div", `${change.kind}・${formatSize(change.size)}${change.lfs ? "・LFS" : ""}`),
    el("div", `変更日時 ${formatLocalTime(change.mtime || change.committed_at)}`),
    el("div", `コミット ${shortCommit(change.commit)}`),
  );
  return cell;
}

let conflictProject = null;
let conflictView = null;
let conflictApplying = false;
// The project whose conflict screen is being read. Reading both sides can
// take a few seconds, so the row and the message say so meanwhile.
let conflictLoading = null;
const CONFLICT_LOADING = "競合の内容を読み込んでいます。数秒かかることがあります…";

async function openConflict(path) {
  if (conflictApplying || conflictLoading) return;
  conflictLoading = path;
  message.textContent = CONFLICT_LOADING;
  redrawRows();
  try {
    conflictView = await tauriInvoke("conflict_view", { path });
    conflictProject = path;
    if (message.textContent === CONFLICT_LOADING) message.textContent = "";
    renderConflict();
  } catch (error) {
    showError(error);
  } finally {
    conflictLoading = null;
    redrawRows();
  }
}

function renderConflict() {
  const panel = document.querySelector("#conflict-panel");
  const body = document.querySelector("#conflict-body");
  body.replaceChildren();
  panel.hidden = false;
  document.querySelector("#conflict-title").textContent = `競合の解決：${conflictProject}`;
  const table = el("table", undefined, "conflict-table");
  const head = el("tr");
  for (const name of ["ファイル", "このPC", "相手のPC", "採用"]) head.append(el("th", name));
  table.append(head);
  conflictView.files.forEach((entry, index) => {
    const file = entry;
    const row = el("tr");
    row.append(el("td", file.path, "path"));
    row.append(sideCell(file.local, "このPC"), sideCell(file.remote, "相手"));
    const choice = el("td");
    if (file.conflict) {
      for (const [value, label] of [["local", "このPC"], ["remote", "相手"]]) {
        const wrap = el("label", undefined, "check");
        const radio = document.createElement("input");
        radio.type = "radio";
        radio.name = `take-${index}`;
        radio.value = value;
        radio.dataset.path = file.path;
        wrap.append(radio, document.createTextNode(label));
        choice.append(wrap);
      }
    } else {
      choice.textContent = file.default_take === "local" ? "このPCの変更を反映" : "相手の変更を反映";
    }
    row.append(choice);
    table.append(row);
  });
  body.append(table);
}

function collectChoices() {
  return [...document.querySelectorAll("#conflict-body input[type=radio]:checked")].map((radio) => ({
    path: radio.dataset.path,
    take: radio.value,
  }));
}

function chooseAll(take) {
  if (conflictApplying) return;
  for (const radio of document.querySelectorAll("#conflict-body input[type=radio]")) {
    radio.checked = radio.value === take;
  }
}

async function applyConflict() {
  if (conflictApplying || !conflictView) return;
  const choices = collectChoices();
  const needed = conflictView.files.filter((file) => file.conflict).length;
  if (choices.length < needed) {
    showError("まだ選んでいないファイルがあります。");
    return;
  }
  conflictApplying = true;
  message.textContent = "";
  const panel = document.querySelector("#conflict-panel");
  const progress = document.querySelector("#conflict-progress");
  panel.setAttribute("aria-busy", "true");
  for (const control of panel.querySelectorAll("button, input")) control.disabled = true;
  progress.textContent = "選んだ内容を適用しています。取得・復元・送信が終わるまでお待ちください。";
  try {
    const report = await tauriInvoke("conflict_apply", { path: conflictProject, choices });
    if (!["synced", "pending-push"].includes(report.phase) && !report.pushed) {
      throw new Error(`適用は完了していません（${report.phase}）。${(report.messages || []).slice(-1)[0] || ""}`);
    }
    panel.hidden = true;
    message.textContent = report.pushed
      ? "選んだ内容で確定し、送信しました。"
      : `確定しました（${report.phase}）。${(report.messages || []).slice(-1)[0] || ""}`;
    refreshSync();
  } catch (error) {
    showError(error);
  } finally {
    conflictApplying = false;
    panel.setAttribute("aria-busy", "false");
    for (const control of panel.querySelectorAll("button, input")) control.disabled = false;
    progress.textContent = "";
  }
}

async function loadSettings() {
  try {
    const settings = await tauriInvoke("settings_get");
    document.querySelector("#set-debounce").value = settings.debounce_seconds;
    document.querySelector("#set-pull").value = settings.pull_interval_seconds;
    document.querySelector("#set-retry").value = settings.retry_seconds;
    document.querySelector("#set-clone-root").value = settings.clone_root || "";
    document.querySelector("#set-unity-path").value = settings.unity_path || "";
    document.querySelector("#autostart").checked = await tauriInvoke("autostart_get");
    renderToken(await tauriInvoke("token_state"));
  } catch (error) {
    showError(error);
  }
}

function renderToken(state) {
  document.querySelector("#token-url").value = state.server_url || "";
  document.querySelector("#token-user").value = state.username || "";
  document.querySelector("#token-value").value = "";
  document.querySelector("#connect-value").value = "";
  document.querySelector("#pair-value").value = "";
  if (state.server_url) document.querySelector("#pair-url").value = state.server_url;
  document.querySelector("#token-allow-http").checked = Boolean(state.plain_http_allowed);
  const text = state.registered
    ? "登録済みです（トークン自体は表示しません）。"
    : state.signed_in
      ? "このサーバーにはブラウザでサインイン済みです。同期はこのサインインを使うので、トークンの登録は不要です。"
      : state.helper_problem || "まだ登録されていません。";
  // Plain http: said every time the state is shown, next to the URL.
  const note = state.unencrypted_note ? ` ${state.unencrypted_note}` : "";
  document.querySelector("#token-state").textContent = [text + note, checkText(state.check)]
    .filter(Boolean).join("\n");
}

// What registering found out: reachability, the token, its scopes, and ROOT_URL.
function checkText(check) {
  if (!check) return "";
  const lines = [];
  if (check.reachable && check.token_valid && !(check.problems || []).length) {
    const base = check.can_create_repository
      ? "サーバーに届き、トークンが有効で、取り込み（リポジトリの作成）と同期に要る権限があることを確かめました。"
      : "サーバーに届き、トークンが有効なことを確かめました。";
    const rootOk = check.root_url_status === "ok"
      ? "サーバーのアドレスの設定も合っています。"
      : "";
    lines.push(base + rootOk);
  }
  for (const problem of check.problems || []) lines.push(`要対応：${problem}`);
  const notes = [...(check.notes || [])];
  if (
    check.root_url_status === "unknown"
    && !notes.some((note) => note.includes("FORGEJO_ROOT_URL"))
  ) {
    notes.push("サーバーのアドレスの設定（FORGEJO_ROOT_URL）は確かめられませんでした。");
  }
  for (const note of notes) lines.push(`未確認：${note}`);
  return lines.join("\n");
}

// The URL as typed, without surrounding spaces. The scheme is not guessed:
// the backend asks for http:// or https:// when it is missing.
function tokenForm() {
  return {
    serverUrl: document.querySelector("#token-url").value.trim(),
    username: document.querySelector("#token-user").value.trim(),
    allowPlainHttp: document.querySelector("#token-allow-http").checked,
  };
}

document.querySelector("#settings-save").addEventListener("click", async () => {
  try {
    const current = await tauriInvoke("settings_get");
    await tauriInvoke("settings_set", {
      settings: {
        ...current,
        debounce_seconds: Number(document.querySelector("#set-debounce").value),
        pull_interval_seconds: Number(document.querySelector("#set-pull").value),
        retry_seconds: Number(document.querySelector("#set-retry").value),
        clone_root: document.querySelector("#set-clone-root").value.trim(),
        unity_path: document.querySelector("#set-unity-path").value.trim(),
      },
    });
    message.textContent = "設定を保存しました。";
    loadSettings();
  } catch (error) {
    showError(error);
  }
});
document.querySelector("#autostart").addEventListener("change", async (event) => {
  try {
    event.target.checked = await tauriInvoke("autostart_set", { enabled: event.target.checked });
    message.textContent = event.target.checked ? "ログイン時の自動起動をオンにしました。" : "自動起動をオフにしました。";
  } catch (error) {
    showError(error);
    loadSettings();
  }
});
document.querySelector("#token-save").addEventListener("click", async () => {
  const field = document.querySelector("#token-value");
  try {
    const state = await tauriInvoke("token_register", { ...tokenForm(), token: field.value });
    renderToken(state);
    const problems = (state.check && state.check.problems) || [];
    message.textContent = (problems.length
      ? "トークンを OS の資格情報ストアに登録しましたが、直すところがあります（下の「アクセストークン」の欄）。"
      : "トークンを OS の資格情報ストアに登録しました。")
      + (state.unencrypted_note ? ` ${state.unencrypted_note}` : "");
  } catch (error) {
    field.value = "";
    showError(error);
  }
});
// The server address and the one-time passphrase that the server's
// setup.sh shows. The backend makes this PC's own token; the passphrase
// field is cleared whether it worked or not.
document.querySelector("#pair-save").addEventListener("click", async () => {
  const field = document.querySelector("#pair-value");
  const user = document.querySelector("#pair-user").value.trim();
  try {
    const outcome = await tauriInvoke("token_pair", {
      serverUrl: document.querySelector("#pair-url").value.trim(),
      username: user || null,
      passphrase: field.value,
      allowPlainHttp: document.querySelector("#token-allow-http").checked,
    });
    renderToken(outcome);
    const problems = (outcome.check && outcome.check.problems) || [];
    message.textContent = (problems.length
      ? `この PC のトークン「${outcome.token_name}」を登録しましたが、直すところがあります（下の「アクセストークン」の欄）。`
      : `この PC のトークン「${outcome.token_name}」を登録しました。合言葉はもう要りません。`)
      + (outcome.unencrypted_note ? ` ${outcome.unencrypted_note}` : "");
  } catch (error) {
    field.value = "";
    showError(error);
  }
});
// One pasted value with the URL, user name and token (vccsync1:…). The
// backend reads it; the field is cleared whether it worked or not.
document.querySelector("#connect-save").addEventListener("click", async () => {
  const field = document.querySelector("#connect-value");
  try {
    const state = await tauriInvoke("token_connect", {
      connection: field.value,
      allowPlainHttp: document.querySelector("#token-allow-http").checked,
    });
    renderToken(state);
    const problems = (state.check && state.check.problems) || [];
    message.textContent = (problems.length
      ? "接続の文字列で登録しましたが、直すところがあります（下の「アクセストークン」の欄）。"
      : "接続の文字列で登録しました。")
      + (state.unencrypted_note ? ` ${state.unencrypted_note}` : "");
  } catch (error) {
    field.value = "";
    showError(error);
  }
});
// The string for another PC goes to the clipboard only; it is not shown.
document.querySelector("#connect-copy").addEventListener("click", async () => {
  try {
    const text = await tauriInvoke("token_connection_string");
    await navigator.clipboard.writeText(text);
    message.textContent = "接続の文字列をコピーしました。ほかの PC のアプリに貼り付けてください。パスワードと同じ秘密なので、チャットや公開の場所には貼らないでください。";
  } catch (error) {
    showError(error);
  }
});
document.querySelector("#token-forget").addEventListener("click", async () => {
  try {
    renderToken(await tauriInvoke("token_forget"));
    message.textContent = "登録を削除しました。";
  } catch (error) {
    showError(error);
  }
});
document.querySelector("#notices-clear").addEventListener("click", async () => {
  await tauriInvoke("notices_dismiss", {});
  refreshSync();
});
document.querySelector("#conflict-all-local").addEventListener("click", () => chooseAll("local"));
document.querySelector("#conflict-all-remote").addEventListener("click", () => chooseAll("remote"));
document.querySelector("#conflict-apply").addEventListener("click", applyConflict);
document.querySelector("#conflict-close").addEventListener("click", () => {
  document.querySelector("#conflict-panel").hidden = true;
});

// ---- M4: onboarding from the switch, list ② and clone ----

let onboardPath = null;
let onboardView = null;
let onboardBusy = false;
// The destination the screen last proposed. A field still holding it was not
// edited by hand, so a new proposal may replace it.
let onboardSuggested = "";

function closeOnboard() {
  document.querySelector("#onboard-panel").hidden = true;
  document.querySelector("#onboard-dest").value = "";
  onboardView = null;
  onboardPath = null;
  onboardSuggested = "";
}

function lines(parent, title, items, className) {
  if (!items || items.length === 0) return;
  parent.append(el("h3", title));
  const list = el("ul", undefined, className || "plain");
  for (const text of items) list.append(el("li", text));
  parent.append(list);
}

function ignoredLabel(entry) {
  if (entry.kind === "unity") return `${entry.path}（Unity が作り直すもの）`;
  if (entry.kind === "packages") return `${entry.path}（各PCで vrc-get resolve が復元するもの）`;
  return entry.path;
}

// `inPlace` asks for "この場所で同期を始める". Checking again on the same
// screen (another name) keeps the mode it has.
async function openOnboard(path, name, keepMessage, inPlace) {
  if (onboardBusy) return;
  if (!keepMessage) message.textContent = "";
  const keepInPlace = inPlace === undefined
    && path === onboardPath && Boolean(onboardView) && onboardView.mode === "in-place";
  try {
    const view = await tauriInvoke("onboard_plan", {
      path,
      repoName: name || null,
      inPlace: Boolean(inPlace) || keepInPlace,
    });
    const dest = document.querySelector("#onboard-dest");
    if (path !== onboardPath || !dest.value || dest.value === onboardSuggested) {
      dest.value = view.suggested_dest || "";
    }
    onboardSuggested = view.suggested_dest || "";
    onboardView = view;
    onboardPath = path;
    renderOnboard();
  } catch (error) {
    showError(error);
  }
}

function renderOnboard() {
  const view = onboardView;
  const plan = view.plan;
  const panel = document.querySelector("#onboard-panel");
  panel.hidden = false;
  const titles = {
    onboard: "取り込み",
    copy: "コピーを作って取り込み",
    retry: "取り込みの再開",
    "in-place": "この場所で同期を始める",
  };
  document.querySelector("#onboard-title").textContent = `${titles[view.mode] || "取り込み"}：${plan.folder_name}`;
  document.querySelector("#onboard-name").value = plan.repo_name;
  // The folder field is the copy destination, and for a taken name also
  // where the server side would be cloned.
  const copy = view.mode === "copy";
  const taken = Boolean(plan.name_taken);
  document.querySelector("#onboard-dest-label").hidden = !copy && !taken;
  document.querySelector("#onboard-dest-text").textContent = copy && taken
    ? "コピー先、または clone 先のフォルダ（存在しないか空のフォルダ）"
    : taken
      ? "clone 先のフォルダ（存在しないか空のフォルダ）"
      : "コピー先のフォルダ（存在しないか空のフォルダ）";
  const body = document.querySelector("#onboard-body");
  body.replaceChildren();
  body.append(
    el("p", `サーバー：${view.server_url}（${plan.owner || "未確認"}）`, "path"),
    el("p", `送るファイル ${plan.files} 件・${formatSize(plan.bytes)}（うち LFS ${plan.lfs_files} 件・${formatSize(plan.lfs_bytes)}）`),
    el("p", `Unity ${plan.unity_version || "不明"}`, "path"),
  );
  if (view.mode === "in-place") {
    body.append(el("p", "コピーを作らず、このフォルダ（ALCOM の一覧にあるもの）にそのまま同期の準備を足します。下の「このフォルダに書くもの」以外は消さず、移動せず、中身も変えません。", "reason"));
  }
  if (view.mode !== "copy") {
    lines(body, "このフォルダに書くもの", plan.writes);
  }
  const blocks = (plan.integrity.findings || [])
    .filter((item) => item.severity === "block")
    .map((item) => `${item.code}: ${item.path}（${item.detail}）`);
  lines(body, "止める理由", [...plan.stop_reasons, ...blocks], "plain stop");
  lines(body, "確認してください（送信は止めません）", plan.warnings);
  lines(body, "送らないもの", (plan.ignored || []).map(ignoredLabel));
  lines(body, "前回の取り込みで残っているもの", plan.leftovers);
  const choices = document.querySelector("#onboard-choices");
  choices.hidden = !plan.name_taken;
  if (plan.name_taken) {
    body.append(el("p", `サーバーに同じ名前のリポジトリ「${plan.name_taken.name}」があります。自動では結び付けず、どちらも変更していません。`, "reason stop"));
  }
  document.querySelector("#onboard-rename").disabled = !plan.alternative_name;
  const run = document.querySelector("#onboard-run");
  run.disabled = !plan.can_run;
  run.textContent = view.mode === "in-place" ? "この場所で始める（初回送信）" : "初回送信";
}

function setOnboardBusy(busy, text) {
  onboardBusy = busy;
  const panel = document.querySelector("#onboard-panel");
  panel.setAttribute("aria-busy", busy ? "true" : "false");
  for (const control of panel.querySelectorAll("button, input")) control.disabled = busy;
  document.querySelector("#onboard-progress").textContent = text || "";
  if (!busy && onboardView) {
    document.querySelector("#onboard-run").disabled = !onboardView.plan.can_run;
    document.querySelector("#onboard-rename").disabled = !onboardView.plan.alternative_name;
  }
}

function reportText(report) {
  const parts = [report.message, ...(report.warnings || []).map((w) => `注意：${w}`)];
  if (report.leftovers && report.leftovers.length) {
    parts.push(`残っているもの：${report.leftovers.join("、")}`);
  }
  return parts.filter(Boolean).join("\n");
}

// Reloading the list replaces the message, so the result goes on top after it.
async function reloadKeeping(text) {
  await reload();
  if (text) {
    message.textContent = [text, message.textContent].filter(Boolean).join("\n");
  }
}

async function runOnboard() {
  if (onboardBusy || !onboardView || !onboardView.plan.can_run) return;
  const repoName = document.querySelector("#onboard-name").value.trim();
  if (repoName !== onboardView.plan.repo_name) {
    showError("名前を変えたときは「この名前でもう一度確認」を押してください。");
    return;
  }
  message.textContent = "";
  setOnboardBusy(true, "取り込んでいます。初回送信は大きなプロジェクトだと時間がかかります。");
  let result = "";
  let reopen = null;
  try {
    const report = onboardView.mode === "copy"
      ? await tauriInvoke("onboard_copy", {
        source: onboardPath,
        dest: document.querySelector("#onboard-dest").value.trim(),
        repoName,
      })
      : onboardView.mode === "in-place"
        ? await tauriInvoke("onboard_in_place", { path: onboardPath, repoName })
        : await tauriInvoke("onboard_run", { path: onboardPath, repoName });
    result = reportText(report);
    if (report.status === "done") {
      closeOnboard();
    } else if (report.status === "partial") {
      // A copy now exists (or files were made here): continue from that
      // folder, whose screen lists what was left.
      reopen = report.path;
    } else if (report.plan) {
      onboardView = { ...onboardView, plan: report.plan };
      renderOnboard();
    }
  } catch (error) {
    result = String(error);
  } finally {
    setOnboardBusy(false);
  }
  await reloadKeeping(result);
  // A stopped start continues as a retry of that folder (its row says so).
  if (reopen) await openOnboard(reopen, null, true, false);
  refreshSync();
}

async function abandonOnboard(path) {
  if (onboardBusy) return;
  try {
    const report = await tauriInvoke("onboard_abandon", { path });
    if (onboardPath === path) closeOnboard();
    await reloadKeeping(reportText(report));
  } catch (error) {
    showError(error);
  }
}

async function loadServer(quiet) {
  const list = document.querySelector("#server-projects");
  try {
    const view = await tauriInvoke("server_projects");
    list.replaceChildren();
    for (const entry of view.projects || []) {
      const item = el("li", undefined, "project");
      item.append(
        el("h2", entry.repo.name),
        el("p", `作成：${entry.created_by}・${formatLocalTime(entry.created_at)}　更新：${formatLocalTime(entry.repo.updated_at)}　約 ${formatSize((entry.repo.size_kb || 0) * 1024)}`, "path"),
      );
      const label = el("label", "clone 先（存在しないか空のフォルダ）");
      const dest = document.createElement("input");
      dest.type = "text";
      dest.value = joinPath(view.clone_root, entry.repo.name);
      label.append(dest);
      item.append(label, actionButton("clone して同期を始める", () => cloneServer(entry.repo.name, dest.value.trim())));
      list.append(item);
    }
    if ((view.projects || []).length === 0) {
      list.append(el("li", "このPCに無いプロジェクトはサーバーにありません。", "note"));
    }
    for (const warning of view.warnings || []) list.append(el("li", `注意: ${warning}`, "note"));
  } catch (error) {
    if (quiet) {
      // Keep the result above; only add why the list was not refreshed.
      message.textContent = `${message.textContent}\nサーバーの一覧を読み直せませんでした: ${error}`;
    } else {
      showError(error);
    }
  }
}

function joinPath(root, name) {
  if (!root) return name;
  const sep = root.includes("\\") && !root.includes("/") ? "\\" : "/";
  return root.endsWith(sep) ? `${root}${name}` : `${root}${sep}${name}`;
}

let cloneBusy = false;

async function cloneServer(repoName, dest, fromPanel) {
  if (cloneBusy || (fromPanel && onboardBusy)) return;
  cloneBusy = true;
  const progress = "clone しています。LFS と VPM の復元まで続けて行います。";
  message.textContent = progress;
  if (fromPanel) setOnboardBusy(true, progress);
  const box = document.querySelector("#clone-result");
  try {
    const outcome = await tauriInvoke("server_clone", { repoName, dest: dest || null });
    box.hidden = false;
    box.replaceChildren(
      el("p", outcome.enabled ? "同期をオンにしました。" : "スイッチはオフのままです。", "reason"),
      el("p", outcome.alcom_hint, "reason"),
      actionButton("パスをコピー", () => copyText(outcome.path), true),
      actionButton("フォルダを開く", () => tauriInvoke("folder_open", { path: outcome.path }).catch(showError), true),
    );
    if (fromPanel) {
      setOnboardBusy(false);
      closeOnboard();
    }
    await reloadKeeping([
      outcome.message,
      outcome.registry_note,
      ...(outcome.warnings || []).map((w) => `注意：${w}`),
    ].filter(Boolean).join("\n"));
    await loadServer(true);
    refreshSync();
  } catch (error) {
    showError(error);
  } finally {
    if (fromPanel && onboardBusy) setOnboardBusy(false);
    cloneBusy = false;
  }
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    message.textContent = "パスをコピーしました。";
  } catch (error) {
    showError(`コピーできませんでした。手で選んでください：${text}`);
  }
}

document.querySelector("#onboard-run").addEventListener("click", runOnboard);
document.querySelector("#onboard-check").addEventListener("click", () => {
  if (onboardPath) openOnboard(onboardPath, document.querySelector("#onboard-name").value.trim());
});
document.querySelector("#onboard-rename").addEventListener("click", () => {
  if (onboardView && onboardView.plan.alternative_name) {
    openOnboard(onboardPath, onboardView.plan.alternative_name);
  }
});
document.querySelector("#onboard-clone-instead").addEventListener("click", () => {
  if (!onboardView || !onboardView.plan.name_taken) return;
  const dest = document.querySelector("#onboard-dest").value.trim() || onboardView.suggested_dest;
  cloneServer(onboardView.plan.name_taken.name, dest, true);
});
document.querySelector("#onboard-cancel").addEventListener("click", () => {
  if (onboardBusy) return;
  closeOnboard();
  message.textContent = "取り込みをやめました。何も変更していません。";
});
document.querySelector("#onboard-close").addEventListener("click", () => {
  if (onboardBusy) return;
  closeOnboard();
});
document.querySelector("#server-load").addEventListener("click", loadServer);
document.querySelector("#server-save").addEventListener("click", async () => {
  try {
    renderToken(await tauriInvoke("server_set", tokenForm()));
    message.textContent = "サーバーの URL とユーザー名を保存しました（トークンは保存していません）。";
  } catch (error) {
    showError(error);
  }
});

// ---- 同期して Unity を起動 (§10.1) and the open-unsynced recovery (§4.4) ----

// The rows are redrawn every few seconds, so what is running lives here.
let lastSnap = null;
let rowBusy = null;
let recoverProject = null;

// States where the row shows what to do instead of a launch button.
const NO_LAUNCH = [
  "paused-conflict",
  "paused-open-unsynced",
  "paused-missing",
  "unity-crash-suspected",
  "unity-running",
  "waiting-launch",
];

function rowButton(label, onClick, secondary) {
  const button = actionButton(label, onClick, secondary);
  button.disabled = Boolean(rowBusy);
  return button;
}

function appendRowActions(item, project) {
  if (rowBusy && rowBusy.path === project.path) {
    item.append(el("p", rowBusy.text, "reason"));
  }
  if (project.state === "paused-open-unsynced") {
    item.append(el("p", "Unity を閉じてから「復帰の操作を選ぶ」で、「同期をやり直す」か「この状態を記録する」を選んでください。選ぶまで自動同期は止めたままです。", "reason"));
    item.append(rowButton("復帰の操作を選ぶ…", () => openRecover(project.path)));
  }
  if (project.state === "unity-crash-suspected") {
    item.append(el("p", "対処：Unity Hub か ALCOM でこのプロジェクトを一度開き、Unity を普通に閉じてください。Unity が Temp/UnityLockfile を片付けると、同期が自動で再開します（このアプリは lockfile を消しません）。", "reason"));
    item.append(actionButton("フォルダを開く", () => tauriInvoke("folder_open", { path: project.path }).catch(showError), true));
  }
  if (!NO_LAUNCH.includes(project.state)) {
    item.append(rowButton("同期して Unity を起動", () => launchUnity(project.path)));
  }
}

function redrawRows() {
  if (lastSnap) renderSync(lastSnap);
}

function lastMessage(report) {
  return (report.messages || []).filter((line) => !line.startsWith("unity:")).slice(-1)[0] || "";
}

async function launchUnity(path) {
  if (rowBusy) return;
  rowBusy = { path, text: "同期してから Unity を起動します。取得と送信が終わるまでお待ちください（自動同期の途中なら、その終わりを待ちます）。" };
  message.textContent = "";
  redrawRows();
  try {
    const outcome = await tauriInvoke("unity_launch", { path });
    message.textContent = outcome.launched
      ? `同期が終わったので Unity を起動しました（${outcome.editor}）。`
      : `Unity は起動していません。${outcome.reason}`;
  } catch (error) {
    showError(`Unity は起動していません。${error}`);
  } finally {
    rowBusy = null;
    redrawRows();
    refreshSync();
  }
}

function setRecoverBusy(busy, text) {
  const panel = document.querySelector("#recover-panel");
  panel.setAttribute("aria-busy", busy ? "true" : "false");
  for (const id of ["#recover-retry", "#recover-record", "#recover-close"]) {
    document.querySelector(id).disabled = busy;
  }
  document.querySelector("#recover-progress").textContent = text || "";
}

async function openRecover(path) {
  if (rowBusy) return;
  message.textContent = "";
  try {
    const view = await tauriInvoke("recover_view", { path });
    recoverProject = path;
    renderRecover(view);
  } catch (error) {
    showError(error);
  }
}

function renderRecover(view) {
  document.querySelector("#recover-panel").hidden = false;
  document.querySelector("#recover-title").textContent = `同期の途中で Unity が開かれました：${recoverProject}`;
  const body = document.querySelector("#recover-body");
  body.replaceChildren();
  if (!view.open_unsynced) {
    body.append(el("p", "復帰が必要な状態ではなくなっています。閉じてください。", "reason"));
  }
  if (view.unity_open) {
    body.append(el("p", "Unity が開いています。閉じてから選んでください（開いている間は実行しません）。", "reason stop"));
  }
  const changes = [...(view.changes || [])];
  if (view.more_changes) changes.push(`ほか ${view.more_changes} 件`);
  if (changes.length) {
    lines(body, "このPCの変更（「この状態を記録する」で記録されるもの）", changes);
  } else {
    body.append(el("p", "このPCに未記録の変更はありません。", "path"));
  }
  for (const id of ["#recover-retry", "#recover-record"]) {
    document.querySelector(id).disabled = !view.open_unsynced;
  }
}

async function applyRecover(choice) {
  if (rowBusy || !recoverProject) return;
  const path = recoverProject;
  const progress = choice === "retry"
    ? "同期をやり直しています。LFS の取得とパッケージの復元が終わるまでお待ちください。"
    : "いまの状態を記録しています。";
  rowBusy = { path, text: progress };
  message.textContent = "";
  setRecoverBusy(true, progress);
  redrawRows();
  try {
    const report = await tauriInvoke("recover_apply", { path, choice });
    if (report.phase === "open-unsynced") {
      throw new Error(`復帰は完了していません。${lastMessage(report)}`);
    }
    document.querySelector("#recover-panel").hidden = true;
    recoverProject = null;
    if (choice === "record") {
      message.textContent = report.committed
        ? "いまの状態を記録しました。自動同期に戻り、次の周期でサーバーへ送ります。"
        : "記録する変更はありませんでした。自動同期に戻りました。";
    } else {
      message.textContent = report.phase === "synced"
        ? "同期をやり直し、最新になりました。自動同期に戻りました。"
        : `同期をやり直しました（${report.phase}）。自動同期に戻り、続きはそちらで行います。${lastMessage(report)}`;
    }
  } catch (error) {
    showError(error);
  } finally {
    rowBusy = null;
    setRecoverBusy(false);
    redrawRows();
    refreshSync();
  }
}

document.querySelector("#recover-retry").addEventListener("click", () => applyRecover("retry"));
document.querySelector("#recover-record").addEventListener("click", () => applyRecover("record"));
document.querySelector("#recover-close").addEventListener("click", () => {
  if (rowBusy && rowBusy.path === recoverProject) return;
  document.querySelector("#recover-panel").hidden = true;
  recoverProject = null;
});

function listenSync() {
  const bridge = window.__TAURI__;
  if (!bridge || !bridge.event || !bridge.event.listen) return;
  bridge.event.listen("sync-status", (event) => renderSync(event.payload));
  bridge.event.listen("sync-notice", () => refreshSync());
  bridge.event.listen("switch-off-choose", (event) => openSwitchOff(event.payload));
}

// ---- §10A.5 switch off / on, §10A.6 moved folders ----

let switchOffPath = null;
let switchOffBusy = false;
let switchOffConflict = false;

function setSwitchOffBusy(busy, text) {
  switchOffBusy = busy;
  const panel = document.querySelector("#switch-off-panel");
  panel.setAttribute("aria-busy", busy ? "true" : "false");
  document.querySelector("#switch-off-push").disabled = busy || switchOffConflict;
  document.querySelector("#switch-off-keep").disabled = busy;
  document.querySelector("#switch-off-cancel").disabled = busy;
  document.querySelector("#switch-off-progress").textContent = text || "";
}

// The unsent question with the last commit's time, in local time with the
// zone name like the conflict screen and the notices. The service sends the
// time as ISO 8601 in `last_commit_at` and leaves it out of `message`.
function switchOffText(result) {
  if (result.state === "choose" && result.unpushed > 0 && result.last_commit_at) {
    return `このPCに未送信の変更が ${result.unpushed} 件あります（最終：${formatLocalTime(result.last_commit_at)}）。`;
  }
  return result.message;
}

function openSwitchOff(result) {
  switchOffPath = result.path;
  switchOffConflict = Boolean(result.conflict);
  const lines = [switchOffText(result)];
  if (switchOffConflict) {
    lines.push("競合で一時停止中のため、送信はできません。退避ブランチと競合の情報は残ります。");
  }
  document.querySelector("#switch-off-text").textContent = lines.filter(Boolean).join("\n");
  document.querySelector("#switch-off-panel").hidden = false;
  setSwitchOffBusy(false);
}

function closeSwitchOff() {
  switchOffPath = null;
  switchOffConflict = false;
  document.querySelector("#switch-off-panel").hidden = true;
  setSwitchOffBusy(false);
}

function showSwitched(payload) {
  render(registryOf(payload));
  const result = payload.result || {};
  if (result.message) {
    message.textContent = `${result.message}\n${message.textContent}`;
  }
}

async function switchOff(path, mode) {
  if (switchOffBusy) return;
  setSwitchOffBusy(true, mode === "push" ? "送信しています。終わるまで待ってください…" : "オフにしています（実行中の同期は終わるまで待ちます）…");
  message.textContent = "";
  try {
    const payload = await tauriInvoke("project_switch_off", { path, mode, ...scope() });
    const result = payload.result || {};
    if (result.state === "choose" || result.state === "failed") {
      render(registryOf(payload));
      openSwitchOff({ ...result, path: result.path || path });
      message.textContent = switchOffText(result) || "";
    } else {
      closeSwitchOff();
      showSwitched(payload);
    }
  } catch (error) {
    showError(error);
  } finally {
    setSwitchOffBusy(false);
  }
}

async function switchOn(path) {
  message.textContent = "同期を再開しています（取得して、オフの間に履歴が分かれていないか確かめます）…";
  try {
    const payload = await tauriInvoke("project_switch_on", { path, ...scope() });
    message.textContent = "";
    showSwitched(payload);
  } catch (error) {
    showError(error);
  }
}

function relocateField(path) {
  const box = el("div", undefined, "row");
  const input = document.createElement("input");
  input.type = "text";
  input.spellcheck = false;
  input.placeholder = "新しい場所（絶対パス）";
  input.className = "relocate";
  box.append(input, actionButton("新しい場所を指定", () => relocateProject(path, input.value.trim())));
  return box;
}

async function relocateProject(path, newPath) {
  if (!newPath) {
    showError("新しい場所のフォルダのパスを入力してください。");
    return;
  }
  message.textContent = "";
  try {
    showSwitched(await tauriInvoke("project_relocate", { path, newPath, ...scope() }));
  } catch (error) {
    showError(error);
  }
}

document.querySelector("#switch-off-push").addEventListener("click", () => {
  if (switchOffPath) return switchOff(switchOffPath, "push");
});
document.querySelector("#switch-off-keep").addEventListener("click", () => {
  if (switchOffPath) return switchOff(switchOffPath, "keep");
});
document.querySelector("#switch-off-cancel").addEventListener("click", () => {
  if (switchOffBusy) return;
  closeSwitchOff();
  message.textContent = "オンのままです。";
});

listen();
listenSync();
reload();
refreshSync();
loadSettings();
