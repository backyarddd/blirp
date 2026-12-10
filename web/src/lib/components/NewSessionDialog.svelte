<script lang="ts">
  import { untrack } from 'svelte';
  import Cloud from '@lucide/svelte/icons/cloud';
  import Laptop from '@lucide/svelte/icons/laptop';
  import Monitor from '@lucide/svelte/icons/monitor';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import { api, errorMessage } from '../api/client';
  import type {
    AgentInfo,
    CloneJob,
    DownloadJob,
    EffortLevel,
    LaunchSession,
    ModelSpec,
    PermissionMode,
    ProjectFiles,
    ProviderInfo,
    ProvidersOverview,
    SessionPreset,
    WorktreeRecipeSummary,
  } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { dialogs } from '../dialogs.svelte';
  import { formatBytes, pickHubRoot } from '../files';
  import {
    EFFORT_ORDER,
    PERMISSION_ORDER,
    compactPermissionLabel,
    effortLabel,
    formatTokens,
    permissionLabel,
  } from '../harness/stream.svelte';
  import { folderOn, recentFolders } from '../machines';
  import { isMac, isWindows } from '../prefs';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { agentLabel } from '../status';
  import { formatRelative } from '../time';
  import FolderPicker from './FolderPicker.svelte';
  import Modal from './Modal.svelte';

  let engineTab: 'harness' | 'pty' = $state('harness');
  let source: 'project' | 'path' | 'chat' = $state('project');
  let projectId = $state('');
  let path = $state('');
  /** Project mode: start in another folder, which is then added to the project. */
  let otherFolder = $state(false);
  let folder = $state('');
  let browsingFolder = $state(false);
  let agent = $state('');
  let prompt = $state('');
  let worktree = $state(false);
  let baseBranch = $state('');
  let lastBranchProjectId = '';
  let branches = $state.raw<string[]>([]);
  let worktreeRecipe = $state.raw<WorktreeRecipeSummary | null>(null);
  let trustingRecipe = $state(false);
  let injectMemory = $state(true);
  /** Set once the user toggles the box: the agent's default no longer overrides it. */
  let injectTouched = false;
  let bypass = $state(false);
  let memoryDefaults: { inject: boolean; disabled: string[] } = { inject: true, disabled: [] };
  /** Machine to run on; '' is this machine. */
  let target = $state('');
  let submitting = $state(false);
  let formError: string | null = $state(null);
  let defaultAgent: string | undefined;

  // Native harness configuration state
  const CUSTOM_MODEL_VALUE = '__custom__';
  let localProvidersOverview = $state.raw<ProvidersOverview | null>(null);
  let remoteProvidersOverview = $state.raw<ProvidersOverview | null>(null);
  let providersLoading = $state(false);
  let refreshingProviders = $state(false);
  let providersError: string | null = $state(null);
  let providerId = $state('');
  let modelId = $state('');
  let customModelMode = $state(false);
  let effort: EffortLevel = $state('medium');
  let permissionMode: PermissionMode = $state('ask');
  let presets: SessionPreset[] = $state.raw([]);
  let compareMode = $state(false);
  let secondProviderId = $state('');
  let secondModelId = $state('');
  let secondCustomModelMode = $state(false);

  let formEl: HTMLFormElement | undefined = $state();

  const open = $derived(app.newSession.open);
  const synced = $derived((app.sync?.role ?? app.health?.role ?? 'standalone') !== 'standalone');
  const remote = $derived(target !== '');
  const isLocalTarget = $derived(!target || target === app.selfId);
  const targetName = $derived(remote ? app.machineName(target) : (app.health?.machine.name ?? 'this machine'));
  const cloud = $derived(remote && app.remote(target)?.cloud === true);
  // The hub first (cloud sessions), then the other paired machines.
  const others = $derived(
    app.machines
      .filter((m) => m.id !== app.selfId)
      .sort((a, b) => Number(b.id === app.cloudId) - Number(a.id === app.cloudId) || a.name.localeCompare(b.name)),
  );
  const project = $derived(app.projectById.get(projectId));
  const chatsProject = $derived(
    app.projects.find((p) => p.chats && (remote ? p.id === `chats-${target}` : p.is_home)) ??
      app.projects.find((p) => p.chats),
  );
  /** No folder on any machine: sessions start in the target machine's blirp workspace. */
  const folderless = $derived(project !== undefined && project.paths.length === 0);
  const showWorktree = $derived(source === 'project' && !otherFolder && project?.is_git === true);

  // Platform-appropriate folder path placeholder for target machine.
  const targetOs = $derived.by(() => {
    if (remote) return (app.machineById.get(target)?.os ?? '').toLowerCase();
    const os = app.health?.machine.os?.toLowerCase();
    if (os) return os;
    return isWindows ? 'windows' : isMac ? 'macos' : 'linux';
  });
  const pathPlaceholder = $derived(
    targetOs.includes('win')
      ? 'C:\\Users\\you\\project'
      : targetOs.includes('mac') || targetOs.includes('darwin')
        ? '/Users/you/project'
        : '/home/you/project',
  );

  // Provider / Model derived catalog (target machine's catalog when remote)
  const providersOverview = $derived(remote ? remoteProvidersOverview : localProvidersOverview);
  const allProviders = $derived(providersOverview?.providers ?? []);
  const apiProviders = $derived(
    [...allProviders.filter((p) => p.kind === 'native_api')].sort(
      (a, b) => Number(b.configured) - Number(a.configured),
    ),
  );
  const subProviders = $derived(
    [...allProviders.filter((p) => p.kind !== 'native_api')].sort(
      (a, b) => Number(b.configured) - Number(a.configured),
    ),
  );
  const selectedProvider: ProviderInfo | undefined = $derived(allProviders.find((p) => p.id === providerId));
  const selectedProviderModels: ModelSpec[] = $derived(selectedProvider?.models ?? []);
  const selectedModel: ModelSpec | undefined = $derived(
    selectedProviderModels.find((m) => m.model_id === modelId),
  );
  const availableEfforts = $derived(
    selectedModel ? selectedModel.effort_levels : EFFORT_ORDER,
  );
  const secondProvider: ProviderInfo | undefined = $derived(allProviders.find((p) => p.id === secondProviderId));
  const secondProviderModels: ModelSpec[] = $derived(secondProvider?.models ?? []);

  function bestModelForProvider(pid: string, overview: ProvidersOverview | null): string {
    const p = overview?.providers.find((x) => x.id === pid);
    if (!p) return 'default';
    if (overview && pid === overview.default_provider) {
      const defMod = p.models.find((m) => m.model_id === overview.default_model);
      if (defMod) return defMod.model_id;
    }
    return p.models[0]?.model_id ?? 'default';
  }

  function syncEffortForModel(p: ProviderInfo | undefined, mid: string): void {
    const m = p?.models.find((x) => x.model_id === mid);
    if (m && m.effort_levels.length > 0 && !m.effort_levels.includes(effort)) {
      effort = m.effort_levels[0] ?? 'medium';
    }
  }

  function selectProvider(pid: string): void {
    providerId = pid;
    customModelMode = false;
    const nextModel = bestModelForProvider(pid, providersOverview);
    modelId = nextModel;
    const p = allProviders.find((x) => x.id === pid);
    syncEffortForModel(p, nextModel);
  }

  function selectModel(val: string): void {
    if (val === CUSTOM_MODEL_VALUE) {
      customModelMode = true;
      if (selectedProviderModels.some((m) => m.model_id === modelId) || modelId === 'default') {
        modelId = '';
      }
      return;
    }
    customModelMode = false;
    modelId = val;
    syncEffortForModel(selectedProvider, val);
  }

  function selectSecondProvider(pid: string): void {
    secondProviderId = pid;
    secondCustomModelMode = false;
    const p = allProviders.find((x) => x.id === pid);
    if (!p) {
      secondModelId = 'default';
      return;
    }
    const alt = pid === providerId ? p.models.find((m) => m.model_id !== modelId) : undefined;
    secondModelId = alt?.model_id ?? bestModelForProvider(pid, providersOverview);
  }

  function selectSecondModel(val: string): void {
    if (val === CUSTOM_MODEL_VALUE) {
      secondCustomModelMode = true;
      if (secondProviderModels.some((m) => m.model_id === secondModelId) || secondModelId === 'default') {
        secondModelId = '';
      }
      return;
    }
    secondCustomModelMode = false;
    secondModelId = val;
  }

  function ensureSecondModel(): void {
    if (secondProviderId && secondModelId) return;
    secondCustomModelMode = false;
    const candidates: { pid: string; mid: string; configured: boolean }[] = [];
    for (const p of allProviders) {
      for (const m of p.models) {
        candidates.push({ pid: p.id, mid: m.model_id, configured: p.configured });
      }
    }
    const diffConfigured = candidates.find(
      (c) => c.configured && (c.pid !== providerId || c.mid !== modelId),
    );
    const diffAny = candidates.find((c) => c.pid !== providerId || c.mid !== modelId);
    const pick = diffConfigured ?? diffAny ?? candidates[0];
    if (pick) {
      secondProviderId = pick.pid;
      secondModelId = pick.mid;
    } else if (allProviders[0]) {
      secondProviderId = allProviders[0].id;
      secondModelId = 'default';
    }
  }

  function applyPreset(preset: SessionPreset): void {
    providerId = preset.provider_id;
    modelId = preset.model_id;
    const p = allProviders.find((x) => x.id === preset.provider_id);
    customModelMode = Boolean(preset.model_id) && !(p?.models.some((m) => m.model_id === preset.model_id) ?? false);
    effort = preset.effort;
    permissionMode = preset.permission_mode;
    if (showWorktree) worktree = preset.worktree;
  }

  let refreshSeq = 0;
  async function refreshProviders(): Promise<void> {
    if (refreshingProviders) return;
    refreshingProviders = true;
    providersError = null;
    const seq = ++refreshSeq;
    const currentTarget = target;
    try {
      const overview = currentTarget
        ? await api.machines.providers(currentTarget, true)
        : await api.providers.list(true);
      if (seq !== refreshSeq || currentTarget !== target) return;
      if (currentTarget) {
        remoteProvidersOverview = overview;
      } else {
        localProvidersOverview = overview;
      }
      const currentProv = overview.providers.find((p) => p.id === providerId);
      if (!currentProv) {
        pickDefaultHarnessModel(overview);
      } else if (!customModelMode && !currentProv.models.some((m) => m.model_id === modelId)) {
        modelId = bestModelForProvider(currentProv.id, overview);
        syncEffortForModel(currentProv, modelId);
      }
      if (compareMode) {
        const secProv = overview.providers.find((p) => p.id === secondProviderId);
        if (!secProv) {
          secondProviderId = '';
          secondModelId = '';
          ensureSecondModel();
        } else if (!secondCustomModelMode && !secProv.models.some((m) => m.model_id === secondModelId)) {
          secondModelId = bestModelForProvider(secProv.id, overview);
        }
      }
    } catch (e) {
      if (seq !== refreshSeq || currentTarget !== target) return;
      providersError = currentTarget
        ? `Could not refresh providers on ${app.machineName(currentTarget)}: ${errorMessage(e)}`
        : errorMessage(e);
    } finally {
      if (seq === refreshSeq) refreshingProviders = false;
    }
  }

  // Agents are detected on the machine that runs the session: another machine is asked through the hub.
  let remoteAgents: AgentInfo[] | null = $state.raw(null);
  let remoteAgentsError: string | null = $state(null);
  const agentList = $derived(remote ? (remoteAgents ?? []) : app.agents);
  const installed = $derived(agentList.filter((a) => a.installed));
  const chosen = $derived(agentList.find((a) => a.id === agent));
  const notLoggedIn = $derived(chosen?.auth?.logged_in === false);

  // Where the project lives on the target machine; null when it has no folder there yet.
  const targetFolder = $derived(remote ? folderOn(project, target) : null);
  const cloneable = $derived(project?.paths.some((p) => p.local && p.git_remote !== null) === true);
  const recents = $derived(remote ? recentFolders(app.sessions, app.projects, target) : []);
  const localFolder = $derived(project?.paths.find((p) => p.local)?.path ?? null);

  // The project's folders on the hub (project file sync): a machine without a folder can
  // download a copy, the hub can start from its own copy (includes uncommitted changes).
  let hubFiles: ProjectFiles | null = $state.raw(null);
  let hubFilesFor = '';
  const hubRoot = $derived(synced && source === 'project' ? pickHubRoot(hubFiles) : null);
  const runOn = $derived(target || (app.selfId ?? ''));
  const localMissing = $derived(!remote && source === 'project' && project !== undefined && !project.paths.some((p) => p.local));
  let download: DownloadJob | null = $state.raw(null);
  let downloadError: string | null = $state(null);
  let downloadPoll: ReturnType<typeof setTimeout> | undefined;

  $effect(() => {
    const id = projectId;
    if (!open || !synced || !app.canFiles || !id || id === hubFilesFor) return;
    untrack(() => {
      hubFilesFor = id;
      hubFiles = null;
      api.files
        .project(id)
        .then((f) => {
          if (hubFilesFor === id) hubFiles = f;
        })
        .catch((e: unknown) => console.warn('blirp: project files unavailable', e));
    });
  });

  async function startDownload(): Promise<void> {
    if (!hubRoot) return;
    downloadError = null;
    const machine = runOn;
    try {
      download = await api.files.download(machine, hubRoot.root_id, cloneParent || undefined);
      pollDownload(download.id, machine);
    } catch (e) {
      app.noteForbidden(e);
      downloadError = errorMessage(e);
    }
  }

  function pollDownload(job: string, machine: string): void {
    downloadPoll = setTimeout(async () => {
      if (machine !== runOn || download?.id !== job) return;
      try {
        const j = await api.files.downloadJob(machine, job);
        if (machine !== runOn || download?.id !== job) return;
        download = j;
        if (j.state === 'running') return pollDownload(job, machine);
        if (j.state === 'done') {
          // The copy is that machine's folder of this project now.
          source = 'path';
          path = j.dest;
          app.toast(`Copied into ${j.dest} on ${app.machineName(machine)}${j.note ? ` (${j.note})` : ''}`, 'info');
        } else {
          downloadError = j.error ?? 'the download failed';
        }
      } catch (e) {
        downloadError = `Lost track of the download: ${errorMessage(e)}`;
      }
    }, 1000);
  }

  let browsing = $state(false);
  let clone: CloneJob | null = $state.raw(null);
  let cloneError: string | null = $state(null);
  /** Folder on the target to clone/download into; empty for its `~/blirp`. */
  let cloneParent = $state('');
  let pickingParent = $state(false);
  let pickingDownloadParent = $state(false);
  let clonePoll: ReturnType<typeof setTimeout> | undefined;

  // Reset the form each time the dialog opens; untracked so later store updates don't wipe input.
  let opens = 0;
  $effect(() => {
    if (open) untrack(() => void init(++opens));
  });

  function resetTargetState(): void {
    browsing = false;
    browsingFolder = false;
    pickingParent = false;
    pickingDownloadParent = false;
    clone = null;
    cloneError = null;
    cloneParent = '';
    clearTimeout(clonePoll);
    download = null;
    downloadError = null;
    clearTimeout(downloadPoll);
  }

  function pickDefaultHarnessModel(overview: ProvidersOverview | null): void {
    if (!overview || overview.providers.length === 0) return;
    // Prefer configured default_provider first, then any configured/ready provider
    // (including auto-detected Codex / Claude Code CLIs), then fallback to unconfigured default.
    const defProv =
      overview.providers.find((p) => p.id === overview.default_provider && p.configured && p.models.length > 0) ??
      overview.providers.find((p) => p.configured && p.models.length > 0) ??
      overview.providers.find((p) => p.id === overview.default_provider && p.models.length > 0) ??
      overview.providers.find((p) => p.models.length > 0) ??
      overview.providers.find((p) => p.configured) ??
      overview.providers[0];
    if (!defProv) return;
    providerId = defProv.id;
    customModelMode = false;
    modelId = bestModelForProvider(defProv.id, overview);
    syncEffortForModel(defProv, modelId);
  }

  async function init(token: number): Promise<void> {
    engineTab = 'harness';
    formError = null;
    const prefillPrompt = app.newSession.prompt;
    const prefillWorktree = app.newSession.worktree;
    prompt = prefillPrompt ?? '';
    const preset = app.newSession.projectId;
    const presetMachine = app.newSession.machineId;
    if (preset && app.realProjects.some((p) => p.id === preset)) {
      source = 'project';
      projectId = preset;
    } else if (app.realProjects.length > 0) {
      source = 'project';
      projectId = app.realProjects[0]?.id ?? '';
    } else if (chatsProject) {
      source = 'chat';
      projectId = '';
    } else {
      source = 'path';
      projectId = '';
    }
    path = '';
    otherFolder = false;
    folder = '';
    target = '';
    agent = '';
    worktree = prefillWorktree ?? false;
    baseBranch = '';
    lastBranchProjectId = '';
    branches = [];
    worktreeRecipe = null;
    injectMemory = true;
    injectTouched = false;
    bypass = false;
    presets = [];
    compareMode = false;
    providerId = '';
    modelId = '';
    customModelMode = false;
    secondProviderId = '';
    secondModelId = '';
    secondCustomModelMode = false;
    ++refreshSeq;
    refreshingProviders = false;
    remoteAgents = null;
    remoteProvidersOverview = null;
    providersError = null;
    providersLoading = true;
    resetTargetState();
    const [settings, overview] = await Promise.all([
      api.settings.get().catch((e: unknown) => {
        console.warn('blirp: settings unavailable for new session defaults', e);
        return null;
      }),
      api.providers.list().catch((e: unknown) => {
        providersError = errorMessage(e);
        return null;
      }),
      app.refreshAgents(),
      synced ? app.refreshMachines() : Promise.resolve(),
    ]);
    if (token !== opens) return;
    providersLoading = false;
    if (settings?.config.harness) {
      effort = settings.config.harness.default_effort;
      permissionMode = settings.config.harness.default_permission_mode;
      presets = settings.config.harness.presets ?? [];
    }
    if (overview) {
      localProvidersOverview = overview;
      pickDefaultHarnessModel(overview);
    }
    // Defaults arrive after the dialog is usable; never overwrite a choice made meanwhile.
    defaultAgent = settings?.config.agents.default;
    if (!agent) agent = installed.find((a) => a.id === defaultAgent)?.id ?? installed[0]?.id ?? '';
    if (prefillWorktree === undefined && !worktree) worktree = settings?.config.sessions.worktree_default ?? false;
    memoryDefaults = {
      inject: settings?.config.memory.inject ?? true,
      disabled: settings?.config.memory.inject_disabled_agents ?? [],
    };
    if (!injectTouched) injectMemory = injectDefault(agent);
    if (presetMachine && others.some((m) => m.id === presetMachine)) {
      void pickTarget(presetMachine);
    }
  }

  function injectDefault(a: string): boolean {
    return memoryDefaults.inject && !memoryDefaults.disabled.includes(a);
  }

  // Another agent can have memory turned off in settings: follow it until the box is touched.
  $effect(() => {
    const a = agent;
    if (!injectTouched) untrack(() => (injectMemory = injectDefault(a)));
  });

  let agentsSeq = 0;
  async function pickTarget(id: string): Promise<void> {
    if (id === target) return;
    target = id;
    resetTargetState();
    remoteAgents = null;
    remoteAgentsError = null;
    remoteProvidersOverview = null;
    providerId = '';
    modelId = '';
    secondProviderId = '';
    secondModelId = '';
    providersError = null;
    ++refreshSeq;
    refreshingProviders = false;
    customModelMode = false;
    secondCustomModelMode = false;
    const mine = ++agentsSeq;
    if (id === '') {
      agent = installed.find((a) => a.id === agent)?.id ?? installed.find((a) => a.id === defaultAgent)?.id ?? installed[0]?.id ?? '';
      pickDefaultHarnessModel(localProvidersOverview);
      if (compareMode) ensureSecondModel();
      return;
    }
    // A project without a folder there and nothing to clone: start from a folder on that machine.
    if (source === 'project' && !folderless && folderOn(project, id) === null && !cloneable) source = 'path';
    providersLoading = true;
    const [agentsRes, provRes] = await Promise.allSettled([
      api.machines.agents(id),
      api.machines.providers(id),
    ]);
    if (mine !== agentsSeq) return;
    providersLoading = false;
    if (agentsRes.status === 'fulfilled') {
      const list = agentsRes.value;
      remoteAgents = list;
      const ok = list.filter((a) => a.installed);
      agent = ok.find((a) => a.id === agent)?.id ?? ok.find((a) => a.id === defaultAgent)?.id ?? ok[0]?.id ?? '';
    } else {
      remoteAgentsError = `Could not reach ${app.machineName(id)}: ${errorMessage(agentsRes.reason)}`;
    }
    if (provRes.status === 'fulfilled') {
      remoteProvidersOverview = provRes.value;
      pickDefaultHarnessModel(provRes.value);
      if (compareMode) ensureSecondModel();
    } else {
      providersError = `Could not load providers on ${app.machineName(id)}: ${errorMessage(provRes.reason)}`;
    }
  }

  async function startClone(): Promise<void> {
    if (!project) return;
    cloneError = null;
    try {
      const req = cloneParent ? { project_id: project.id, parent: cloneParent } : { project_id: project.id };
      clone = await api.machines.clone(target, req);
      pollClone(clone.id, target);
    } catch (e) {
      app.noteForbidden(e);
      cloneError = errorMessage(e);
    }
  }

  function pollClone(job: string, machine: string): void {
    clonePoll = setTimeout(async () => {
      if (machine !== target || clone?.id !== job) return;
      try {
        const j = await api.machines.cloneJob(machine, job);
        if (machine !== target || clone?.id !== job) return;
        clone = j;
        if (j.state === 'running') return pollClone(job, machine);
        if (j.state === 'done') {
          // The launch in that folder joins the same project (matched by git remote).
          source = 'path';
          path = j.dest;
          app.toast(`Cloned into ${j.dest} on ${app.machineName(machine)}`, 'info');
        } else {
          cloneError = j.error ?? 'git clone failed';
        }
      } catch (e) {
        cloneError = `Lost track of the clone: ${errorMessage(e)}`;
      }
    }, 1000);
  }

  function close(): void {
    clearTimeout(clonePoll);
    clearTimeout(downloadPoll);
    hubFilesFor = '';
    app.newSession = { open: false, projectId: null, machineId: null };
  }

  const trimmedModelId = $derived(modelId.trim());
  const trimmedSecondModelId = $derived(secondModelId.trim());
  const canSubmit = $derived(
    !submitting &&
      (engineTab === 'harness'
        ? Boolean(providerId && trimmedModelId && (!compareMode || (secondProviderId && trimmedSecondModelId)))
        : Boolean(agent)),
  );

  $effect(() => {
    const open = app.newSession.open;
    const pid = source === 'project' ? projectId : '';
    const active = open && isLocalTarget && showWorktree && worktree && pid.length > 0;
    if (!active) {
      branches = [];
      worktreeRecipe = null;
      if (!open || pid !== lastBranchProjectId) {
        baseBranch = '';
        lastBranchProjectId = pid;
      }
      return;
    }
    let cancelled = false;
    if (pid !== lastBranchProjectId) {
      baseBranch = '';
      lastBranchProjectId = pid;
    }
    void Promise.all([
      api.projects.branches(pid).catch(() => null),
      api.projects.worktreeRecipe(pid).catch(() => null),
    ]).then(([br, rec]) => {
      if (cancelled) return;
      branches = br?.branches ?? [];
      worktreeRecipe = rec;
    });
    return () => {
      cancelled = true;
    };
  });

  async function trustWorktreeRecipe(): Promise<void> {
    const recipe = worktreeRecipe;
    const repoRoot = recipe?.repo_root;
    if (!recipe || !repoRoot || trustingRecipe || !app.admin) return;
    const lines: string[] = [
      `Repository: ${repoRoot}`,
      '',
      'Trusting this repository allows blirp to run these worktree commands:',
    ];
    if (recipe.setup_command) {
      lines.push(`• setup: ${recipe.setup_command}`);
    }
    if (recipe.archive_command) {
      lines.push(`• archive: ${recipe.archive_command}`);
    }
    for (const [name, cmd] of Object.entries(recipe.run_commands ?? {})) {
      lines.push(`• run.${name}: ${cmd}`);
    }
    const ok = await dialogs.confirm({
      title: 'Trust worktree scripts?',
      body: lines.join('\n'),
      confirm: 'Trust scripts',
    });
    if (!ok) return;
    trustingRecipe = true;
    try {
      const cur = await api.settings.get();
      const existing = cur.config.harness.trusted_worktree_projects;
      const norm = (p: string) => p.trim().replace(/[\\/]+$/, '').toLowerCase();
      const already = existing.some((p) => norm(p) === norm(repoRoot));
      const next = {
        ...cur.config,
        harness: {
          ...cur.config.harness,
          trusted_worktree_projects: already ? existing : [...existing, repoRoot],
        },
      };
      await api.settings.patch({ config: next, base: cur.config });
      if (projectId) {
        worktreeRecipe = await api.projects.worktreeRecipe(projectId);
      }
      app.toast('Trusted worktree scripts for this repository', 'info');
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not trust worktree scripts: ${errorMessage(e)}`);
    } finally {
      trustingRecipe = false;
    }
  }

  async function submit(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    formError = null;

    let req: LaunchSession;
    if (engineTab === 'harness') {
      if (!providerId || !trimmedModelId) {
        formError = 'Pick a provider and model.';
        return;
      }
      req = {
        agent: providerId,
        engine_kind: selectedProvider?.engine_kind ?? 'native',
        provider_id: providerId,
        model_id: trimmedModelId,
        effort,
        permission_mode: permissionMode,
      };
    } else {
      if (!agent) {
        formError = remote ? `Pick an agent installed on ${targetName}.` : 'Pick an installed agent.';
        return;
      }
      req = { agent, engine_kind: 'pty' };
    }

    if (source === 'chat') {
      if (!chatsProject) {
        formError = 'Chats bucket is not available yet. Pick a project or folder instead.';
        return;
      }
      req.project_id = chatsProject.id;
    } else if (source === 'project') {
      if (!projectId) {
        formError = 'Pick a project.';
        return;
      }
      req.project_id = projectId;
      if (otherFolder) {
        const f = folder.trim();
        if (!f) {
          formError = `Enter or browse to a folder${remote ? ` on ${targetName}` : ''}.`;
          return;
        }
        req.cwd = f;
        req.add_folder = true;
      } else if (remote && targetFolder === null && !folderless) {
        formError = `${project?.name ?? 'This project'} has no folder on ${targetName} yet. ${cloneable ? `Clone it there first.` : `Pick a folder on ${targetName}.`}`;
        return;
      }
      if (showWorktree && worktree) {
        req.worktree = true;
        if (isLocalTarget && baseBranch.trim()) req.base_branch = baseBranch.trim();
      }
    } else {
      const p = path.trim();
      if (!p) {
        formError = remote ? `Enter or browse to a folder on ${targetName}.` : 'Enter a folder path.';
        return;
      }
      req.cwd = p;
    }

    if (prompt.trim()) req.prompt = prompt.trim();
    if (source !== 'chat' && injectTouched) req.inject_memory = injectMemory;
    if (engineTab === 'pty' && agent === 'claude' && bypass) req.bypass_permissions = true;
    if (remote) req.machine = target;

    submitting = true;
    try {
      if (engineTab === 'harness' && compareMode) {
        if (!secondProviderId || !trimmedSecondModelId) {
          formError = 'Pick a second provider and model to compare.';
          return;
        }
        const reqA: LaunchSession = {
          ...req,
          ...(showWorktree ? { worktree: true } : {}),
        };
        const reqB: LaunchSession = {
          ...req,
          agent: secondProviderId,
          engine_kind: secondProvider?.engine_kind ?? 'native',
          provider_id: secondProviderId,
          model_id: trimmedSecondModelId,
          ...(showWorktree ? { worktree: true } : {}),
        };
        const [sA, sB] = await Promise.all([api.sessions.launch(reqA), api.sessions.launch(reqB)]);
        app.upsertSession(sA);
        app.upsertSession(sB);
        app.setPanes([sA.id, sB.id]);
        close();
        navigate(href.sessions(sA.id));
        return;
      }
      const s = await api.sessions.launch(req);
      app.upsertSession(s);
      close();
      app.showLaunched(s.id);
    } catch (err) {
      app.noteForbidden(err);
      formError = errorMessage(err);
    } finally {
      submitting = false;
    }
  }

  function onPromptKeydown(e: KeyboardEvent): void {
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
      e.preventDefault();
      if (canSubmit) formEl?.requestSubmit();
    }
  }
</script>

<Modal {open} title="New session" onclose={close}>
  <form bind:this={formEl} id="new-session" onsubmit={submit}>
    <div class="engine-tabs" role="tablist" aria-label="Session engine">
      <button
        type="button"
        role="tab"
        class="engine-tab"
        aria-selected={engineTab === 'harness'}
        class:active={engineTab === 'harness'}
        onclick={() => (engineTab = 'harness')}
      >
        <Sparkles size={14} aria-hidden="true" />
        <span>Native Harness</span>
      </button>
      <button
        type="button"
        role="tab"
        class="engine-tab"
        aria-selected={engineTab === 'pty'}
        class:active={engineTab === 'pty'}
        onclick={() => (engineTab = 'pty')}
      >
        <TerminalIcon size={14} aria-hidden="true" />
        <span>Terminal / CLI</span>
      </button>
    </div>

    {#if synced && others.length > 0}
      <div class="field top">
        <div class="row">
          <span id="run-on">Run on</span>
          <span class="spacer"></span>
          <a class="small faint" href={href.settings('sync')} onclick={close}>Manage PCs</a>
        </div>
        <div class="targets" role="radiogroup" aria-labelledby="run-on">
          <button type="button" class="target" role="radio" aria-checked={!remote} class:active={!remote} onclick={() => pickTarget('')}>
            <Laptop size={16} aria-hidden="true" />
            <span class="tname">This machine</span>
            <span class="tsub faint ellipsis">{app.health?.machine.name ?? ''}</span>
          </button>
          {#each others as m (m.id)}
            {@const isCloud = m.id === app.cloudId || m.role === 'hub'}
            {@const isOffline = m.online === false}
            <button
              type="button"
              class="target"
              class:cloud={isCloud}
              class:offline={isOffline}
              class:active={target === m.id}
              role="radio"
              aria-checked={target === m.id}
              onclick={() => pickTarget(m.id)}
            >
              {#if isCloud}<Cloud size={16} aria-hidden="true" />{:else}<Monitor size={16} aria-hidden="true" />{/if}
              <span class="tname ellipsis">{isCloud ? `Cloud (${m.name})` : m.name}</span>
              <span class="tsub faint ellipsis">
                {#if isOffline}Offline{:else if isCloud}Online · stays awake{:else}Online · {m.os}{/if}
              </span>
            </button>
          {/each}
        </div>
        {#if cloud}
          <span class="hint">
            Runs on {targetName}, your hub. Close or sleep this computer and the session keeps going; reopen blirp to
            pick it up where it is. {targetName} is kept awake while sessions run.
          </span>
        {:else if remote}
          <span class="hint">Runs on {targetName} through the hub; its live stream and diffs appear right here.</span>
        {/if}
        {#if remoteAgentsError}<span class="hint warn" role="alert">{remoteAgentsError}</span>{/if}
      </div>
    {:else if app.admin}
      <div class="link-pc-hint">
        <span class="small faint">Running on {app.health?.machine.name ?? 'this PC'}.</span>
        <a class="small" href={href.settings('sync')} onclick={close}>Link another PC to run remote sessions →</a>
      </div>
    {/if}

    <div class="pills top" role="radiogroup" aria-label="Where to start">
      <button
        type="button"
        class="pill"
        role="radio"
        aria-checked={source === 'project'}
        class:active={source === 'project'}
        disabled={app.realProjects.length === 0}
        onclick={() => (source = 'project')}>Project</button
      >
      <button
        type="button"
        class="pill"
        role="radio"
        aria-checked={source === 'path'}
        class:active={source === 'path'}
        onclick={() => (source = 'path')}>{remote ? `Folder on ${targetName}` : 'Folder path'}</button
      >
      <button
        type="button"
        class="pill"
        role="radio"
        aria-checked={source === 'chat'}
        class:active={source === 'chat'}
        disabled={!chatsProject}
        onclick={() => (source = 'chat')}>Chat</button
      >
    </div>

    {#if source === 'chat'}
      <p class="hint top">
        Starts a standalone chat belonging to no project (no project memory injected). You can move it to a project later.
      </p>
    {:else if source === 'project'}
      <label class="field top">
        <span>Project</span>
        <select class="select" bind:value={projectId} required onchange={() => resetTargetState()}>
          {#each app.realProjects as p (p.id)}
            <option value={p.id}>{p.name}{p.is_git ? '' : p.paths.length === 0 ? ' (no folder)' : ' (folder)'}</option>
          {/each}
        </select>
        {#if otherFolder}
          <!-- The folder below is used instead. -->
        {:else if folderless}
          <span class="hint" data-testid="workspace-hint">
            In {remote ? `${targetName}'s` : "this machine's"} blirp workspace{!remote && project?.workspace ? ':' : ''}
            {#if !remote && project?.workspace}<span class="mono">{project.workspace}</span>{/if}
          </span>
        {:else if remote}
          {#if targetFolder}<span class="hint mono ellipsis">{targetFolder} on {targetName}</span>{/if}
        {:else if localFolder}
          <span class="hint mono ellipsis">{localFolder}</span>
        {/if}
      </label>
      {#if project && (folderless || !remote || targetFolder !== null)}
        <label class="check field">
          <input type="checkbox" bind:checked={otherFolder} />
          <span>Start in another folder</span>
        </label>
        {#if otherFolder}
          <div class="field">
            <label class="label" for="ns-folder">Folder{remote ? ` on ${targetName}` : ''}</label>
            <div class="row">
              <input id="ns-folder" class="input mono grow" bind:value={folder} placeholder={pathPlaceholder} required spellcheck="false" />
              <button type="button" class="btn" onclick={() => (browsingFolder = !browsingFolder)} aria-expanded={browsingFolder}>
                {browsingFolder ? 'Close' : 'Browse…'}
              </button>
            </div>
            {#if browsingFolder}
              <FolderPicker
                machineId={target || (app.selfId ?? '')}
                machineName={targetName}
                start={folder.trim()}
                onpick={(p) => {
                  folder = p;
                  browsingFolder = false;
                }}
              />
            {/if}
            <span class="hint">For work in a folder elsewhere. It is added to the project, so sessions there, in blirp or not, belong to it.</span>
          </div>
        {/if}
      {/if}
      {#if hubRoot && project && !otherFolder && ((remote && targetFolder === null) || localMissing)}
        {@const h = hubRoot.hub}
        <div class="notice" data-testid="hub-copy-box">
          <p>
            {#if cloud}
              <strong>Use hub copy</strong> (includes uncommitted changes): {targetName} makes its own copy of
              {project.name} from the files on the hub{h ? ` (${h.files} files, ${formatBytes(h.bytes)}, from ${hubRoot.machine_name}, updated ${formatRelative(h.updated_at)})` : ''}.
              Its edits sync back to the hub.
            {:else}
              <strong>Download from hub</strong>{h ? ` (${h.files} files, ${formatBytes(h.bytes)}, from ${hubRoot.machine_name}, updated ${formatRelative(h.updated_at)})` : ''}:
              a copy of {project.name} on {targetName}, with git history when its remote can be cloned there.
            {/if}
          </p>
          {#if download?.state === 'running'}
            <p class="mono small" role="status">Copying into {download.dest}… {download.progress ?? ''}</p>
          {:else if download?.state === 'done'}
            <p class="small" role="status">Copied into <span class="mono">{download.dest}</span>.{download.note ? ` ${download.note}.` : ''}</p>
          {:else}
            <div class="row">
              <button type="button" class="btn sm primary" onclick={startDownload} disabled={!app.control}
                >{cloud ? 'Use hub copy' : `Download to ${targetName}`}</button
              >
              <span class="small faint ellipsis">into <span class="mono">{cloneParent || '~/blirp'}</span></span>
              <button type="button" class="btn sm" onclick={() => (pickingDownloadParent = !pickingDownloadParent)}>
                {pickingDownloadParent ? 'Cancel' : 'Change…'}
              </button>
            </div>
            {#if pickingDownloadParent}
              <FolderPicker
                machineId={runOn}
                machineName={targetName}
                pickLabel="Download into this folder"
                onpick={(p) => {
                  cloneParent = p;
                  pickingDownloadParent = false;
                }}
              />
            {/if}
          {/if}
          {#if downloadError}<pre class="error small" role="alert">{downloadError}</pre>{/if}
        </div>
      {/if}
      {#if remote && project && targetFolder === null && !folderless && !otherFolder}
        <div class="notice" data-testid="clone-box">
          {#if cloneable}
            <p>
              <strong>{project.name}</strong> is not on {targetName} yet. Clone it there from its git remote; {targetName}
              uses its own git credentials, nothing is copied from here.
            </p>
            {#if clone?.state === 'running'}
              <p class="mono small" role="status">Cloning into {clone.dest}… {clone.progress ?? ''}</p>
            {:else if clone?.state === 'done'}
              <p class="small" role="status">Cloned into <span class="mono">{clone.dest}</span>.</p>
            {:else}
              <div class="row">
                <button type="button" class="btn sm primary" onclick={startClone} disabled={!app.control}>Clone on {targetName}</button>
                <span class="small faint ellipsis">into <span class="mono">{cloneParent || '~/blirp'}</span></span>
                <button type="button" class="btn sm" onclick={() => (pickingParent = !pickingParent)}>{pickingParent ? 'Cancel' : 'Change…'}</button>
              </div>
              {#if pickingParent}
                <FolderPicker
                  machineId={target}
                  machineName={targetName}
                  pickLabel="Clone into this folder"
                  onpick={(p) => {
                    cloneParent = p;
                    pickingParent = false;
                  }}
                />
              {/if}
            {/if}
            {#if cloneError}<pre class="error small" role="alert">{cloneError}</pre>{/if}
          {:else}
            <p>
              <strong>{project.name}</strong> has no folder on {targetName} and is not a git repository, so it cannot be
              cloned. Pick an existing folder on {targetName} instead.
            </p>
            <button type="button" class="btn sm" onclick={() => (source = 'path')}>Pick a folder on {targetName}</button>
          {/if}
        </div>
      {/if}
    {:else}
      <div class="field top">
        <label class="label" for="ns-path">Folder{remote ? ` on ${targetName}` : ''}</label>
        <div class="row">
          <input
            id="ns-path"
            class="input mono grow"
            bind:value={path}
            placeholder={pathPlaceholder}
            required
            spellcheck="false"
          />
          <button type="button" class="btn" onclick={() => (browsing = !browsing)} aria-expanded={browsing}>
            {browsing ? 'Close' : 'Browse…'}
          </button>
        </div>
        {#if browsing}
          <FolderPicker
            machineId={target || (app.selfId ?? '')}
            machineName={targetName}
            start={path.trim()}
            onpick={(p) => {
              path = p;
              browsing = false;
            }}
          />
        {/if}
        {#if recents.length > 0}
          <div class="recents" aria-label="Recent folders on {targetName}">
            <span class="small faint">Recent on {targetName}:</span>
            {#each recents as r (r)}
              <button type="button" class="chip mono" title={r} onclick={() => (path = r)}>{r.split(/[\\/]/).filter(Boolean).pop() ?? r}</button>
            {/each}
          </div>
        {/if}
        <span class="hint">
          {#if remote}
            The folder must exist on {targetName}; git is optional. Tools the agent talks to on that machine (for example
            a desktop app behind an MCP server) must run on {targetName} too.
          {:else}
            Any folder works; git is optional. It becomes a project automatically.
          {/if}
        </span>
      </div>
    {/if}

    {#if engineTab === 'harness'}
      {#if presets.length > 0}
        <div class="presets-bar top" role="group" aria-label="Session presets">
          <span class="small faint">Presets:</span>
          {#each presets as preset (preset.name)}
            {@const isCurrent =
              providerId === preset.provider_id &&
              modelId === preset.model_id &&
              effort === preset.effort &&
              permissionMode === preset.permission_mode}
            <button
              type="button"
              class="chip"
              class:active-chip={isCurrent}
              title="{preset.provider_id}/{preset.model_id} · {effortLabel(preset.effort)} · {compactPermissionLabel(preset.permission_mode)}{preset.worktree ? ' · worktree' : ''}"
              onclick={() => applyPreset(preset)}
            >
              {preset.name}
            </button>
          {/each}
        </div>
      {/if}

      <div class="provider-section top">
        <div class="section-hdr">
          <span class="section-title">Harness &amp; Model{remote ? ` on ${targetName}` : ''}</span>
          <button
            type="button"
            class="btn sm refresh-btn"
            title="Refresh installed CLIs and live model lists"
            disabled={providersLoading || refreshingProviders}
            onclick={() => void refreshProviders()}
          >
            <RefreshCw size={12} class={refreshingProviders ? 'spin' : ''} aria-hidden="true" />
            <span>{refreshingProviders ? 'Refreshing…' : 'Refresh'}</span>
          </button>
        </div>

        <div class="provider-grid">
          <div class="field">
            <label class="label" for="ns-provider">Harness / Provider</label>
            <select
              id="ns-provider"
              class="select"
              value={providerId}
              required
              onchange={(e) => selectProvider(e.currentTarget.value)}
            >
              {#if providersLoading && allProviders.length === 0}
                <option value="" disabled>Loading providers{remote ? ` on ${targetName}` : ''}…</option>
              {:else if allProviders.length === 0}
                <option value="" disabled>{providersError ? 'Could not load providers' : 'No providers available'}</option>
              {/if}
              {#if subProviders.length > 0}
                <optgroup label="Auto-Detected CLIs &amp; Subscriptions">
                  {#each subProviders as p (p.id)}
                    <option value={p.id}>
                      {p.display_name}{p.configured ? ' [Ready]' : ' [sign in needed]'}
                    </option>
                  {/each}
                </optgroup>
              {/if}
              {#if apiProviders.length > 0}
                <optgroup label="Direct APIs">
                  {#each apiProviders as p (p.id)}
                    <option value={p.id}>
                      {p.display_name}{p.configured ? ' [Ready]' : ' [API key needed]'}
                    </option>
                  {/each}
                </optgroup>
              {/if}
            </select>
          </div>

          <div class="field">
            <label class="label" for="ns-model">Model</label>
            <select
              id="ns-model"
              class="select"
              value={customModelMode ? CUSTOM_MODEL_VALUE : modelId}
              disabled={!providerId}
              required
              onchange={(e) => selectModel(e.currentTarget.value)}
            >
              {#if !providerId}
                <option value="" disabled>{providersLoading ? 'Loading models…' : 'Select a provider first'}</option>
              {:else}
                {#if !customModelMode && modelId && !selectedProviderModels.some((m) => m.model_id === modelId)}
                  <option value={modelId}>{modelId}</option>
                {/if}
                {#each selectedProviderModels as m (m.model_id)}
                  <option value={m.model_id}>
                    {m.display_name}{m.context_limit > 0 ? ` (${formatTokens(m.context_limit)})` : ''}
                  </option>
                {/each}
                <option value={CUSTOM_MODEL_VALUE}>Custom model ID…</option>
              {/if}
            </select>
          </div>
        </div>

        {#if customModelMode}
          <div class="field custom-model-field">
            <label class="label" for="ns-custom-model">Custom model ID</label>
            <input
              id="ns-custom-model"
              class="input mono"
              type="text"
              bind:value={modelId}
              placeholder="Enter model ID (e.g. claude-opus-4-1, o3, deepseek-chat)"
              required
              spellcheck="false"
            />
          </div>
        {/if}

        {#if selectedProvider && !selectedProvider.configured}
          <span class="hint warn" role="alert">
            {selectedProvider.display_name} is not configured yet.
            <a href={href.settings('providers')} onclick={close}>Configure in Settings &gt; Providers &amp; Models</a>
          </span>
        {:else if providersError}
          <span class="hint warn" role="alert">{providersError}</span>
        {/if}
      </div>

      <label class="check field">
        <input
          type="checkbox"
          bind:checked={compareMode}
          onchange={() => {
            if (compareMode) ensureSecondModel();
          }}
        />
        <span>Compare 2 models <span class="faint">(side-by-side Split View bakeoff)</span></span>
      </label>

      {#if compareMode}
        <div class="provider-section">
          <div class="provider-grid">
            <div class="field">
              <label class="label" for="ns-second-provider">Second Harness / Provider{remote ? ` on ${targetName}` : ''}</label>
              <select
                id="ns-second-provider"
                class="select"
                value={secondProviderId}
                required
                onchange={(e) => selectSecondProvider(e.currentTarget.value)}
              >
                {#if subProviders.length > 0}
                  <optgroup label="Auto-Detected CLIs &amp; Subscriptions">
                    {#each subProviders as p (p.id)}
                      <option value={p.id}>
                        {p.display_name}{p.configured ? ' [Ready]' : ' [sign in needed]'}
                      </option>
                    {/each}
                  </optgroup>
                {/if}
                {#if apiProviders.length > 0}
                  <optgroup label="Direct APIs">
                    {#each apiProviders as p (p.id)}
                      <option value={p.id}>
                        {p.display_name}{p.configured ? ' [Ready]' : ' [API key needed]'}
                      </option>
                    {/each}
                  </optgroup>
                {/if}
              </select>
            </div>

            <div class="field">
              <label class="label" for="ns-second-model">Second Model</label>
              <select
                id="ns-second-model"
                class="select"
                value={secondCustomModelMode ? CUSTOM_MODEL_VALUE : secondModelId}
                disabled={!secondProviderId}
                required
                onchange={(e) => selectSecondModel(e.currentTarget.value)}
              >
                {#if !secondProviderId}
                  <option value="" disabled>Select a provider first</option>
                {:else}
                  {#if !secondCustomModelMode && secondModelId && !secondProviderModels.some((m) => m.model_id === secondModelId)}
                    <option value={secondModelId}>{secondModelId}</option>
                  {/if}
                  {#each secondProviderModels as m (m.model_id)}
                    <option value={m.model_id}>
                      {m.display_name}{m.context_limit > 0 ? ` (${formatTokens(m.context_limit)})` : ''}
                    </option>
                  {/each}
                  <option value={CUSTOM_MODEL_VALUE}>Custom model ID…</option>
                {/if}
              </select>
            </div>
          </div>

          {#if secondCustomModelMode}
            <div class="field custom-model-field">
              <label class="label" for="ns-second-custom-model">Second custom model ID</label>
              <input
                id="ns-second-custom-model"
                class="input mono"
                type="text"
                bind:value={secondModelId}
                placeholder="Enter second model ID"
                required
                spellcheck="false"
              />
            </div>
          {/if}

          {#if secondProvider && !secondProvider.configured}
            <span class="hint warn" role="alert">
              {secondProvider.display_name} is not configured yet.
              <a href={href.settings('providers')} onclick={close}>Configure in Settings &gt; Providers &amp; Models</a>
            </span>
          {/if}
          {#if showWorktree}
            <span class="hint">Both sessions launch in separate git worktrees side-by-side in Split View.</span>
          {:else}
            <span class="hint">Both sessions launch side-by-side in Split View with the same prompt.</span>
          {/if}
        </div>
      {/if}

      <div class="harness-row">
        {#if availableEfforts.length > 1}
          <div class="field">
            <span id="ns-effort">Effort</span>
            <div class="pills" role="radiogroup" aria-labelledby="ns-effort">
              {#each availableEfforts as lvl (lvl)}
                <button
                  type="button"
                  class="pill sm-pill"
                  role="radio"
                  aria-checked={effort === lvl}
                  class:active={effort === lvl}
                  onclick={() => (effort = lvl)}
                >
                  {effortLabel(lvl)}
                </button>
              {/each}
            </div>
          </div>
        {/if}

        <div class="field">
          <span id="ns-perm">Permissions</span>
          <div class="pills" role="radiogroup" aria-labelledby="ns-perm">
            {#each PERMISSION_ORDER as mode (mode)}
              <button
                type="button"
                class="pill sm-pill"
                class:danger-pill={mode === 'bypass' && permissionMode === 'bypass'}
                role="radio"
                aria-checked={permissionMode === mode}
                class:active={permissionMode === mode}
                onclick={() => (permissionMode = mode)}
              >
                {compactPermissionLabel(mode)}
              </button>
            {/each}
          </div>
        </div>
      </div>

      {#if permissionMode === 'bypass'}
        <p class="hint warn top-sm" role="alert">
          Bypass mode runs every tool and shell command without asking. Use only in folders you trust.
        </p>
      {:else}
        <p class="hint top-sm">
          Mode: <span class="mono">{permissionLabel(permissionMode)}</span> (cycle anytime with <kbd>Shift+Tab</kbd>).
        </p>
      {/if}
    {:else}
      <label class="field top">
        <span>Agent{remote ? ` on ${targetName}` : ''}</span>
        <select class="select" bind:value={agent} required>
          {#if agentList.length === 0}
            <option value="" disabled>
              {remote
                ? remoteAgentsError
                  ? 'Could not load agents'
                  : `Detecting agents on ${targetName}…`
                : app.agentsError
                  ? 'Could not load agents'
                  : app.agentsLoaded
                    ? 'No agents detected'
                    : 'Detecting agents…'}
            </option>
          {/if}
          {#each agentList as a (a.id)}
            <option value={a.id} disabled={!a.installed}>
              {a.display_name || agentLabel(a.id)}{a.version ? ` ${a.version}` : ''}{a.installed ? '' : ' (not installed)'}{a.auth?.logged_in === false ? ' (not logged in)' : ''}
            </option>
          {/each}
        </select>
        {#if notLoggedIn}
          <span class="hint warn" role="alert" data-testid="agent-login-warning">
            {#if agent === 'claude'}
              {chosen?.display_name || agentLabel(agent)} is not logged in on {targetName} (as seen by its blirp daemon). A daemon
              started over SSH or by a LaunchAgent on a locked Mac cannot read the login keychain. Run
              <code>claude setup-token</code> on any machine with a browser, then on {targetName}
              <code>blirp agents set-token claude</code> and paste the token (or paste it in that machine's Settings &gt; Agents).
            {:else}
              {chosen?.display_name || agentLabel(agent)} is not logged in on {targetName}. Sign in to {chosen?.display_name || agentLabel(agent)} on {targetName} before starting a session.
            {/if}
          </span>
        {/if}
      </label>
    {/if}

    <label class="field top">
      <span>First prompt <span class="faint">(optional · {isMac ? '⌘' : 'Ctrl+'}Enter to start)</span></span>
      <textarea
        class="textarea"
        rows="3"
        bind:value={prompt}
        placeholder="What should the agent work on?"
        onkeydown={onPromptKeydown}
      ></textarea>
    </label>

    {#if showWorktree}
      <label class="check field">
        <input type="checkbox" bind:checked={worktree} />
        <span>Run in a new git worktree <span class="faint">(isolated branch blirp/&lt;name&gt;)</span></span>
      </label>
      {#if worktree && isLocalTarget}
        <div class="wt-options">
          <label class="field wt-branch-field">
            <span class="label">Base branch</span>
            <select class="select" bind:value={baseBranch}>
              <option value="">Current HEAD</option>
              {#each branches as b (b)}
                <option value={b}>{b}</option>
              {/each}
            </select>
          </label>
          {#if worktreeRecipe?.source}
            {@const hasScripts = worktreeRecipe.has_setup || worktreeRecipe.has_archive || worktreeRecipe.run_scripts.length > 0}
            <div class="wt-recipe-badge">
              <span class="mono">{worktreeRecipe.source}</span>
              <span>· {worktreeRecipe.ports} {worktreeRecipe.ports === 1 ? 'port' : 'ports'}</span>
              {#if hasScripts}
                <span>
                  · scripts: {[
                    ...(worktreeRecipe.has_setup ? ['setup'] : []),
                    ...(worktreeRecipe.has_archive ? ['archive'] : []),
                    ...worktreeRecipe.run_scripts,
                  ].join(', ')}
                </span>
                <span class="wt-trust-pill" class:trusted={worktreeRecipe.trusted}>
                  {worktreeRecipe.trusted ? 'trusted' : 'untrusted'}
                </span>
                {#if !worktreeRecipe.trusted && app.admin && worktreeRecipe.repo_root}
                  <button
                    type="button"
                    class="btn sm"
                    disabled={trustingRecipe}
                    onclick={trustWorktreeRecipe}
                  >
                    {trustingRecipe ? 'Trusting…' : 'Trust scripts'}
                  </button>
                {/if}
              {/if}
            </div>
          {/if}
        </div>
      {/if}
    {/if}

    {#if source !== 'chat'}
      <label class="check field">
        <input type="checkbox" bind:checked={injectMemory} onchange={() => (injectTouched = true)} />
        <span>Inject memory <span class="faint">(brief, decisions and open threads at start)</span></span>
      </label>
    {/if}

    {#if engineTab === 'pty' && agent === 'claude'}
      <label class="check field">
        <input type="checkbox" bind:checked={bypass} />
        <span>Bypass permissions <span class="faint">(--dangerously-skip-permissions)</span></span>
      </label>
      {#if bypass}
        <span class="hint warn" role="alert">Claude Code runs every tool and command without asking. Use it only in folders you trust.</span>
      {/if}
    {/if}

    {#if formError}<p class="error" role="alert">{formError}</p>{/if}
  </form>

  {#snippet footer()}
    <button type="button" class="btn" onclick={close}>Cancel</button>
    <button type="submit" form="new-session" class="btn primary" disabled={!canSubmit}>
      {submitting
        ? 'Starting…'
        : engineTab === 'harness' && compareMode
          ? 'Start comparison'
          : cloud
            ? `Start on ${targetName}`
            : 'Start session'}
      <kbd>{isMac ? '⌘↵' : 'Ctrl+↵'}</kbd>
    </button>
  {/snippet}
</Modal>

<style>
  .engine-tabs {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 4px;
    padding: 3px;
    border-radius: var(--radius);
    background: var(--panel-2);
    border: 1px solid var(--border);
  }
  .engine-tab {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 30px;
    border: 0;
    border-radius: var(--radius-sm);
    background: transparent;
    color: var(--text-2);
    font-size: 13px;
    font-weight: 500;
    cursor: pointer;
    transition:
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .engine-tab:hover {
    color: var(--text);
  }
  .engine-tab.active {
    background: var(--panel);
    color: var(--text);
    font-weight: 600;
    box-shadow: var(--shadow);
  }
  .top {
    margin-top: 14px;
  }
  .top-sm {
    margin: -4px 0 8px;
  }
  .provider-section {
    display: grid;
    gap: 8px;
    margin-bottom: 12px;
  }
  .section-hdr {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .section-title {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text-2);
  }
  .refresh-btn {
    height: 22px;
    padding: 0 7px;
    font-size: 11.5px;
    gap: 4px;
  }
  .refresh-btn :global(.spin) {
    animation: spin 0.9s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  .provider-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 10px;
  }
  .provider-grid .field,
  .custom-model-field {
    margin-bottom: 0;
  }
  @media (max-width: 540px) {
    .provider-grid {
      grid-template-columns: minmax(0, 1fr);
    }
  }
  .harness-row {
    display: flex;
    flex-wrap: wrap;
    gap: 12px;
    align-items: flex-start;
  }
  .harness-row .field {
    margin-bottom: 8px;
  }
  .sm-pill {
    height: 24px;
    padding: 0 9px;
    font-size: 12px;
  }
  .danger-pill {
    color: var(--accent) !important;
  }
  .error {
    color: var(--danger);
    margin: 0;
  }
  pre.error {
    white-space: pre-wrap;
    margin: 6px 0 0;
  }
  .targets {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(170px, 1fr));
    gap: 8px;
  }
  .target {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    align-items: center;
    column-gap: 8px;
    padding: 8px 10px;
    border: 1px solid var(--border);
    border-radius: 10px;
    background: var(--panel);
    color: var(--text);
    text-align: left;
    cursor: pointer;
    font: inherit;
  }
  .target :global(svg) {
    grid-row: span 2;
  }
  .target:hover {
    border-color: var(--border-strong);
  }
  .target.cloud {
    border-color: color-mix(in srgb, var(--accent) 45%, var(--border));
  }
  .target.active {
    background: var(--selected);
    border-color: var(--accent);
    box-shadow: 0 0 0 2px var(--accent-soft);
  }
  .target.offline {
    opacity: 0.6;
  }
  .link-pc-hint {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
    margin-top: 8px;
    padding: 6px 10px;
    border: 1px dashed var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
  }
  .link-pc-hint a {
    color: var(--link);
    text-decoration: none;
  }
  .link-pc-hint a:hover {
    text-decoration: underline;
  }
  .tname {
    font-weight: 600;
  }
  .tsub {
    font-size: 11.5px;
  }
  .hint.warn {
    color: var(--waiting);
  }
  .hint a {
    color: var(--link);
  }
  .notice {
    display: grid;
    gap: 8px;
    margin: 4px 0 12px;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: 10px;
    background: var(--panel-2);
  }
  .notice p {
    margin: 0;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .grow {
    flex: 1;
    min-width: 0;
  }
  .recents {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    margin-top: 6px;
  }
  .chip {
    max-width: 180px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    padding: 2px 8px;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: var(--panel);
    color: var(--text-2);
    font-size: 12px;
    cursor: pointer;
  }
  .chip:hover {
    border-color: var(--border-strong);
    color: var(--text);
  }
  .presets-bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
  }
  .active-chip {
    border-color: var(--focus);
    background: var(--selected);
    color: var(--text);
    font-weight: 600;
  }
  .wt-options {
    display: grid;
    gap: 8px;
    margin: -4px 0 8px 24px;
  }
  .wt-branch-field {
    margin: 0;
  }
  .wt-recipe-badge {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    padding: 6px 10px;
    border: 1px solid var(--border);
    border-radius: 6px;
    background: var(--panel);
    font-size: 12px;
    color: var(--text-2);
  }
  .wt-trust-pill {
    padding: 1px 6px;
    border-radius: 999px;
    font-size: 11px;
    background: var(--waiting-bg);
    color: var(--warn);
  }
  .wt-trust-pill.trusted {
    background: var(--selected);
    color: var(--text);
  }
</style>
