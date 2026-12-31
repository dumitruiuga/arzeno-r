import type { MemoryState } from '../types/messages';
import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { LANGUAGE_OPTIONS, ThemeMode, useI18n } from './i18n';
import { IconX } from './Icons';
import { ConfirmModal, ConfirmRequest } from './ConfirmModal';
import { DEFAULT_REDACTION, REDACTION_CATEGORIES, RedactionCategory, RedactionConfig } from '../types/settings';
import { guessVisionFromName, InstalledItem, StoreItem, AppSettings, ProviderConfig, McpServerConfig, PermissionRule, ProviderType, ReasoningMode, SandboxMode, UpdateInfo, WebSearchConfig, WebSearchProvider } from '../types';
import { NumberField } from './NumberField';

type SettingsData = AppSettings;

export interface SettingsPanelProps {
  /** Category the panel opens on (the header update badge asks for 'about'); defaults to 'interface'. */
  initialCategory?: string;
  initialSettings: SettingsData | null;
  providerModels: Record<string, Array<{ id: string; contextLength?: number; vision?: boolean }>>;
  storeItems: StoreItem[];
  installedItems?: InstalledItem[];
  memory?: MemoryState;
  providerStatus?: Record<string, { state: 'loading' | 'ok' | 'error'; message: string }>;
  storeUpdates?: Record<string, boolean>;
  storeStatus?: { message: string; error?: boolean };
  updateInfo?: UpdateInfo;
  onMessage: (msg: any) => void;
  onClose: () => void;
}

const generateId = (): string =>
  `provider-${Date.now()}-${Math.floor(Math.random() * 100000)}`;

const generateMcpId = (): string =>
  `mcp-${Date.now()}-${Math.floor(Math.random() * 100000)}`;

const STANDARD_PROVIDER_URLS: Record<string, string> = {
  OpenAI: 'https://api.openai.com/v1',
  Anthropic: 'https://api.anthropic.com/v1',
  OpenRouter: 'https://openrouter.ai/api/v1',
  GoogleGemini: 'https://generativelanguage.googleapis.com/v1beta/openai'
};

const withStandardProviderUrls = (value: SettingsData): SettingsData => ({
  ...value,
  providers: value.providers.map((provider) => ({
    ...provider,
    baseUrl: provider.baseUrl || STANDARD_PROVIDER_URLS[provider.type] || provider.baseUrl
  }))
});

/** Ready-made values the user can load into a field and then edit. */
interface SettingExample { label: string; value: string }

const HOOK_EXAMPLES: SettingExample[] = [
  { label: 'Block dangerous commands', value: JSON.stringify({ PreToolUse: [{ matcher: 'run_terminal', command: "node -e \"let s='';process.stdin.on('data',d=>s+=d).on('end',()=>{if(/rm -rf|git push --force|DROP TABLE/i.test(s)){console.error('Blocked: dangerous command');process.exit(2)}})\"", timeout: 10 }] }, null, 2) },
  { label: 'Format after edits', value: JSON.stringify({ PostToolUse: [{ matcher: 'edit_file|write_file|multi_replace_string_in_file', command: 'npx prettier --write .', timeout: 60 }] }, null, 2) },
  { label: 'Run tests when the agent stops', value: JSON.stringify({ Stop: [{ command: 'npm test --silent', timeout: 300 }] }, null, 2) }
];

const LSP_EXAMPLES: SettingExample[] = [
  { label: 'C# (csharp-ls)', value: JSON.stringify({ csharp: { command: 'csharp-ls', extensions: ['.cs'], languageId: 'csharp' } }, null, 2) },
  { label: 'C / C++ (clangd)', value: JSON.stringify({ clangd: { command: 'clangd', extensions: ['.c', '.h', '.cpp', '.hpp'] } }, null, 2) },
  { label: 'PHP (intelephense)', value: JSON.stringify({ php: { command: 'intelephense', args: ['--stdio'], extensions: ['.php'], languageId: 'php' } }, null, 2) }
];

const REDACTION_EXAMPLES: SettingExample[] = [
  { label: 'Client or company name', value: 'ClientCorp' },
  { label: 'Internal servers (srv-12)', value: '/srv-\\d+/' },
  { label: 'Internal addresses (10.x.x.x)', value: '/\\b10\\.\\d{1,3}\\.\\d{1,3}\\.\\d{1,3}\\b/' },
  { label: 'Customer ids (CUST-000123)', value: '/CUST-\\d{6}/' }
];

/** Buttons that load an example into a field; it stays editable. */
const Examples: React.FC<{ title: string; items: SettingExample[]; onPick: (value: string) => void }> = ({ title, items, onPick }) => (
  <div className="settings-examples">
    <small>{title}</small>
    {items.map((item) => <button key={item.label} type="button" className="settings-chip" title={item.value} onClick={() => onPick(item.value)}>{item.label}</button>)}
  </div>
);

/** A JSON editor for a setting too structured for a form (hooks, language servers): only valid JSON is applied. */
const JsonSetting: React.FC<{ label: string; hint: string; invalid: string; value: any; examples: SettingExample[]; examplesTitle: string; onValid: (value: any) => void }> = ({ label, hint, invalid, value, examples, examplesTitle, onValid }) => {
  const [text, setText] = useState(() => JSON.stringify(value, null, 2));
  const [error, setError] = useState(false);
  const change = (next: string) => {
    setText(next);
    try { onValid(JSON.parse(next || '{}')); setError(false); } catch { setError(true); }
  };
  return (
    <div className="settings-json-field">
      <label className="text-xs block">
        {label}
        <textarea className="settings-field settings-json" rows={6} spellCheck={false} value={text} onChange={(event) => change(event.target.value)} />
      </label>
      <small className={`setting-hint setting-hint-block${error ? ' setting-error' : ''}`}>{error ? invalid : hint}</small>
      <Examples title={examplesTitle} items={examples} onPick={change} />
    </div>
  );
};

/** "name<separator>value" entries; an entry still being typed (no separator yet) is left out. */
const parsePairs = (parts: string[], separator: string): Record<string, string> => {
  const pairs: Record<string, string> = {};
  for (const part of parts) {
    const at = part.indexOf(separator);
    if (at > 0 && part.slice(0, at).trim()) pairs[part.slice(0, at).trim()] = part.slice(at + 1).trim();
  }
  return pairs;
};

/**
 * A field for a list or a set of pairs: it shows what is being typed as typed, and the parsed form only after the
 * field is left, so a comma or a half-written name is not wiped by the round trip.
 */
const DraftField: React.FC<{ value: string; onText: (text: string) => void; placeholder: string; multiline?: boolean }> = ({ value, onText, placeholder, multiline }) => {
  const [draft, setDraft] = useState<string | undefined>();
  const props = {
    className: 'settings-field',
    placeholder,
    value: draft ?? value,
    onChange: (event: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) => { setDraft(event.target.value); onText(event.target.value); },
    onBlur: () => setDraft(undefined)
  };
  return multiline ? <textarea rows={3} spellCheck={false} {...props} /> : <input type="text" {...props} />;
};

export const SettingsPanel: React.FC<SettingsPanelProps> = ({ initialCategory, initialSettings, providerModels, storeItems, installedItems = [], memory, providerStatus = {}, storeUpdates = {}, storeStatus, updateInfo, onMessage, onClose }) => {
  const { lang, setLang, theme, setTheme, t } = useI18n();
  const [activeCategory, setActiveCategory] = useState('interface');
  useEffect(() => {
    if (initialCategory) setActiveCategory(initialCategory);
  }, [initialCategory]);
  const [confirmRequest, setConfirmRequest] = useState<ConfirmRequest | null>(null);
  const askRemove = (title: string, detail: string, confirmLabel: string, onConfirm: () => void) => setConfirmRequest({ title, detail, confirmLabel, onConfirm });
  // The About section asks for the update status when it is opened (a recent check is reused by the host).
  useEffect(() => {
    if (activeCategory === 'about') onMessage({ type: 'check-update' });
    if (activeCategory === 'memory') onMessage({ type: 'get-memory' });
  }, [activeCategory]);
  const [modelSearch, setModelSearch] = useState('');
  const [openModelProvider, setOpenModelProvider] = useState<string | null>(null);
  const [storeFilter, setStoreFilter] = useState<'all' | 'skill' | 'agent'>('all');
  const [storeSearch, setStoreSearch] = useState('');
  const [settings, setSettings] = useState<SettingsData>(
    initialSettings ? withStandardProviderUrls(initialSettings) : {
      activeProviderId: '',
      providers: [],
      maxIterations: 160,
      maxContextK: 120,
      contextCompactionThreshold: 0.75,
      autoApplyEdits: false,
      timeoutSeconds: 30,
      streamResponses: true
      ,temperature: 0.2
      ,repeatPenalty: 1.1,
      reasoning: 'auto',
      autoApproveTools: false
      ,permissionRules: []
      ,mcpServers: []
    }
  );

  useEffect(() => {
    if (initialSettings) {
      setSettings(withStandardProviderUrls(initialSettings));
    }
  }, [initialSettings]);

  const savedState = useMemo(() => JSON.stringify(initialSettings ? withStandardProviderUrls(initialSettings) : null), [initialSettings]);
  const unsaved = JSON.stringify(settings) !== savedState;
  const close = () => (unsaved
    ? askRemove(t('settings.discardTitle'), t('settings.discardDetail'), t('settings.discard'), onClose)
    : onClose());

  // The search goes through every category at once and hides what does not have the words (labels, hints and options).
  const [query, setQuery] = useState('');
  const [matches, setMatches] = useState(true);
  const content = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const words = query.toLowerCase().split(/\s+/).filter(Boolean);
    const has = (element?: Element | null) => words.every((word) => (element?.textContent || '').toLowerCase().includes(word));
    let any = false;
    for (const section of Array.from(content.current?.querySelectorAll('.settings-category') || [])) {
      const whole = has(section.querySelector('.settings-category-heading'));
      let shown = whole;
      const items = Array.from(section.querySelectorAll('label, .provider-card, .provider-row, .settings-json-field, .store-card, .settings-section-action'));
      for (const item of items) {
        if (item.parentElement?.closest('.provider-card, .provider-row, .settings-json-field')) continue;
        // A hint that follows its checkbox belongs to it.
        const hint = item.nextElementSibling?.matches('.setting-hint-block') ? item.nextElementSibling : undefined;
        const match = whole || has(item) || (hint && has(hint)) || has(item.closest('.settings-group')?.querySelector('.settings-group-title'));
        for (const element of [item, hint]) element?.classList.toggle('settings-miss', !match);
        if (match) shown = true;
      }
      for (const group of Array.from(section.querySelectorAll('.settings-group'))) group.classList.toggle('settings-miss', !group.querySelector('label:not(.settings-miss), .settings-json-field:not(.settings-miss)'));
      section.classList.toggle('settings-miss', !shown);
      any ||= shown;
    }
    if (any !== matches) setMatches(any);
  });

  const updateProvider = (id: string, patch: Partial<ProviderConfig>) => {
    setSettings((prev) => ({
      ...prev,
      providers: prev.providers.map((p) => (p.id === id ? { ...p, ...patch } : p))
    }));
  };

  const updateMcpServer = (id: string, patch: Partial<McpServerConfig>) => {
    setSettings((prev) => ({
      ...prev,
      mcpServers: prev.mcpServers.map((s) => (s.id === id ? { ...s, ...patch } : s))
    }));
  };

  const addMcpServer = () => {
    const newServer: McpServerConfig = {
      id: generateMcpId(),
      name: '',
      command: '',
      args: [],
      env: {},
      enabled: true
    };
    setSettings((prev) => ({
      ...prev,
      mcpServers: [...(prev.mcpServers || []), newServer]
    }));
  };

  const removeMcpServer = (id: string) => {
    setSettings((prev) => ({
      ...prev,
      mcpServers: (prev.mcpServers || []).filter((s) => s.id !== id)
    }));
  };

  // When a provider's models arrive, remember every context size the server reported (the selected model shows it at once).
  useEffect(() => {
    setSettings((prev) => {
      let changed = false;
      const providers = prev.providers.map((provider) => {
        const known = (providerModels[provider.id] || []).filter((model) => model.contextLength);
        const missing = known.filter((model) => provider.modelContexts?.[model.id] !== model.contextLength);
        const withVision = (providerModels[provider.id] || []).filter((model) => model.vision !== undefined);
        const visionMissing = withVision.filter((model) => provider.modelVision?.[model.id] !== model.vision);
        if (missing.length === 0 && visionMissing.length === 0) return provider;
        changed = true;
        return {
          ...provider,
          modelContexts: { ...(provider.modelContexts || {}), ...Object.fromEntries(known.map((model) => [model.id, model.contextLength as number])) },
          modelVision: { ...(provider.modelVision || {}), ...Object.fromEntries(withVision.map((model) => [model.id, model.vision as boolean])) }
        };
      });
      return changed ? { ...prev, providers } : prev;
    });
  }, [providerModels]);

  const selectModel = (providerId: string, modelId: string) => {
    const model = (providerModels[providerId] || []).find((entry) => entry.id === modelId);
    setSettings((prev) => ({
      ...prev,
      providers: prev.providers.map((provider) => provider.id === providerId ? {
        ...provider,
        model: modelId,
        modelContexts: model?.contextLength
          ? { ...(provider.modelContexts || {}), [modelId]: model.contextLength }
          : provider.modelContexts
      } : provider)
    }));
  };

  const setActive = (id: string) => {
    setSettings((prev) => ({ ...prev, activeProviderId: id }));
  };

  const addProvider = () => {
    const id = generateId();
    setSettings((prev) => ({
      ...prev,
      activeProviderId: id,
      providers: [
        ...prev.providers,
        { id, name: 'New Provider', type: 'OpenAICompatible', baseUrl: 'http://localhost:11434/v1', model: '', apiKey: '' }
      ]
    }));
  };

  const removeProvider = (id: string) => {
    setSettings((prev) => {
      const remaining = prev.providers.filter((p) => p.id !== id);
      const activeProviderId =
        prev.activeProviderId === id
          ? remaining.length > 0
            ? remaining[0].id
            : ''
          : prev.activeProviderId;
      return { ...prev, providers: remaining, activeProviderId };
    });
  };

  const addPermissionRule = () => {
    setSettings((prev) => ({
      ...prev,
      permissionRules: [...(prev.permissionRules || []), { tool: '', matcher: '', decision: 'ask' as const }]
    }));
  };

  const updatePermissionRule = (index: number, patch: Partial<PermissionRule>) => {
    setSettings((prev) => ({
      ...prev,
      permissionRules: (prev.permissionRules || []).map((rule, i) => (i === index ? { ...rule, ...patch } : rule))
    }));
  };

  const removePermissionRule = (index: number) => {
    setSettings((prev) => ({
      ...prev,
      permissionRules: (prev.permissionRules || []).filter((_, i) => i !== index)
    }));
  };

  const redaction: RedactionConfig = { ...DEFAULT_REDACTION, ...settings.redaction, categories: { ...DEFAULT_REDACTION.categories, ...(settings.redaction?.categories || {}) }, customPatterns: settings.redaction?.customPatterns || [] };
  const setRedaction = (patch: Partial<RedactionConfig>) => setSettings((prev) => ({ ...prev, redaction: { ...redaction, ...patch } }));

  const applySettings = () => {
    onMessage({ type: 'settings-change', settings: { ...settings, redaction: { ...redaction, customPatterns: redaction.customPatterns.map((line) => line.trim()).filter(Boolean) } } });
    onClose();
  };

  return (
    <div className={`settings-panel${query.trim() ? ' settings-searching' : ''}`}>
      <div className="settings-title">
        <span>{t('settings.heading')}</span>
        <input type="search" className="settings-field settings-search" value={query} onChange={(event) => setQuery(event.target.value)} placeholder={t('settings.find')} aria-label={t('settings.find')} />
        <button type="button" onClick={close} className="icon-btn" title={t('settings.close')} aria-label={t('settings.close')}>
          <IconX size={14} />
        </button>
      </div>

      <div className="settings-body">
      <nav className="settings-category-nav" aria-label={t('settings.categories')}>
        {[['interface', t('settings.interface')], ['providers', t('settings.providers')], ['permissions', t('settings.permissions')], ['mcp', t('settings.mcp')], ['runtime', t('settings.runtime')], ['store', t('settings.store')], ['memory', t('settings.memory')], ['about', t('settings.about')]].map(([category, label]) => (
          <button
            type="button"
            key={category}
            className={`settings-category-tab${activeCategory === category ? ' settings-category-tab-active' : ''}`}
            aria-pressed={activeCategory === category}
            onClick={() => { setQuery(''); setActiveCategory(category); content.current?.scrollTo(0, 0); }}
          >
            {label}
          </button>
        ))}
      </nav>
      <div className="settings-content" ref={content}>
      {!matches && <p className="settings-empty">{t('settings.noMatch')}</p>}

      <section className="settings-category settings-category-interface" data-active={activeCategory === 'interface'}>
        <div className="settings-category-heading">
          <span className="settings-category-index">01</span>
          <div><strong>{t('settings.interface')}</strong><small>{t('settings.interfaceHint')}</small></div>
        </div>
        <label className="settings-label">
          {t('settings.language')}
          <select className="settings-field" value={lang} onChange={(event) => setLang(event.target.value as typeof lang)}>
            {LANGUAGE_OPTIONS.map((option) => <option key={option.code} value={option.code}>{option.label}</option>)}
          </select>
        </label>
        <label className="settings-label">
          {t('theme.label')}
          <select className="settings-field" value={theme} onChange={(event) => setTheme(event.target.value as ThemeMode)}>
            {(['system', 'light', 'dark'] as const).map((mode) => <option key={mode} value={mode}>{t(`theme.${mode}`)}</option>)}
          </select>
        </label>
      </section>

      <section className="settings-category settings-category-store" data-active={activeCategory === 'store'}>
        <div className="settings-category-heading">
          <span className="settings-category-index">06</span>
          <div><strong>{t('settings.storeTitle')}</strong><small>{t('settings.storeHint')}</small></div>
        </div>
        <div className="store-toolbar">
          <form className="store-search" onSubmit={(event) => { event.preventDefault(); onMessage({ type: 'search-store', query: storeSearch }); }}>
            <input className="settings-field" value={storeSearch} onChange={(event) => setStoreSearch(event.target.value)} placeholder={t('settings.searchOnlineSkills')} aria-label={t('settings.searchOnlineSkills')} />
            <button type="submit" className="settings-button" disabled={storeSearch.trim().length < 2}>{t('settings.search')}</button>
          </form>
          {(['all', 'skill', 'agent'] as const).map((filter) => <button type="button" key={filter} className={`settings-button${storeFilter === filter ? ' settings-button-active' : ''}`} onClick={() => setStoreFilter(filter)}>{filter === 'all' ? t('settings.all') : filter === 'skill' ? t('settings.skills') : t('settings.agents')}</button>)}
          <button type="button" className="settings-button" onClick={() => onMessage({ type: 'refresh-store' })}>{t('settings.refresh')}</button>
          <button type="button" className="settings-button" onClick={() => onMessage({ type: 'open-agent-folder' })}>{t('settings.openFolder')}</button>
        </div>
        <div className="store-local">
          <div className="store-local-copy">
            <strong>{t('store.localTitle')}</strong>
            <small>{t('store.localHint')}</small>
          </div>
          <div className="store-local-actions">
            <button type="button" className="settings-button settings-button-active" onClick={() => onMessage({ type: 'install-local', pick: 'folder' })}>{t('store.fromFolder')}</button>
            <button type="button" className="settings-button" onClick={() => onMessage({ type: 'install-local', pick: 'file' })}>{t('store.fromFile')}</button>
          </div>
        </div>
        {storeStatus && <div className={`store-status${storeStatus.error ? ' store-status-error' : ''}`} role="status">{storeStatus.message}</div>}
        {installedItems.length > 0 && <div className="store-installed">
          <strong className="store-section-title">{t('store.installedTitle', { count: installedItems.length })}</strong>
          {installedItems.filter((item) => storeFilter === 'all' || item.kind === storeFilter).map((item) => (
            <article className="store-card" key={item.path}>
              <div className="store-card-copy">
                <span className="store-kind">{item.kind} · {item.scope === 'project' ? t('store.scopeProject') : t('store.scopeUser')}</span>
                <strong>{item.name}</strong>
                {item.description && <small>{item.description}</small>}
                <small className="settings-path" title={item.path}>{item.path}</small>
              </div>
              <div className="store-card-actions">
                <button type="button" className="settings-button settings-button-danger" onClick={() => onMessage({ type: 'remove-installed', path: item.path })}>{t('settings.uninstall')}</button>
              </div>
            </article>
          ))}
        </div>}
        <strong className="store-section-title">{t('store.catalogTitle')}</strong>
        <div className="store-list">
          {storeItems.filter((item) => storeFilter === 'all' || item.kind === storeFilter).map((item) => (
            <article className="store-card" key={item.id}>
              <div className="store-card-copy"><span className="store-kind">{item.kind} · {item.source === 'skills.sh' ? 'skills.sh' : 'local'}</span><strong>{item.name}</strong><small>{item.description}</small></div>
              <div className="store-card-actions">
                {item.source === 'skills.sh' && item.installed && <button type="button" className="settings-button" onClick={() => onMessage({ type: 'check-store-update', id: item.id })}>{t('settings.checkUpdates')}</button>}
                {item.source === 'skills.sh' && storeUpdates[item.id] && <button type="button" className="settings-button" onClick={() => onMessage({ type: 'update-store-item', id: item.id })}>{t('settings.update')}</button>}
                {(item.source !== 'skills.sh' || !item.installed) && <button type="button" className="settings-button" onClick={() => onMessage({ type: 'install-store-item', id: item.id })}>{t('settings.install')}</button>}
                {item.installed && <><span className="store-installed-badge">{t('settings.installed')}</span><button type="button" className="settings-button settings-button-danger" onClick={() => askRemove(t('confirm.uninstallTitle', { name: item.name || item.id }), t('confirm.uninstallDetail'), t('settings.uninstall'), () => onMessage({ type: 'uninstall-store-item', id: item.id }))}>{t('settings.uninstall')}</button></>}
              </div>
            </article>
          ))}
          {storeItems.length === 0 && <small className="settings-empty">{t('settings.noStoreItems')}</small>}
        </div>
      </section>

      <section className="settings-category settings-category-memory" data-active={activeCategory === 'memory'}>
        <div className="settings-category-heading">
          <span className="settings-category-index">08</span>
          <div><strong>{t('settings.memory')}</strong><small>{t('memory.hint')}</small></div>
        </div>
        {memory && (['user', 'project'] as const).map((target) => <div className="store-installed" key={target}>
          <strong className="store-section-title">{t(target === 'user' ? 'memory.user' : 'memory.project')} · {t('memory.used', { used: memory[target].join('\n§\n').length, limit: memory.limits[target] })}</strong>
          {memory[target].map((entry) => <article className="store-card" key={entry}>
            <div className="store-card-copy"><span className="memory-entry">{entry}</span></div>
            <div className="store-card-actions">
              <button type="button" className="settings-button settings-button-danger" onClick={() => askRemove(t('memory.confirmTitle'), entry, t('settings.remove'), () => onMessage({ type: 'remove-memory', target, entry }))}>{t('settings.remove')}</button>
            </div>
          </article>)}
          {memory[target].length === 0 && <small className="settings-empty">{t('memory.empty')}</small>}
        </div>)}
      </section>

      {/* Provider list */}
      <section className="settings-category settings-category-providers" data-active={activeCategory === 'providers'}>
        <div className="settings-category-heading">
          <span className="settings-category-index">02</span>
          <div><strong>{t('settings.providers')}</strong><small>{t('settings.providersHint')}</small></div>
        </div>
        <div className="provider-list">
        {settings.providers.map((provider, index) => (
          <div
            key={provider.id}
            className="provider-card"
          >
            <div className="provider-heading">
              <span>
                {t('settings.provider', { index: index + 1 })}
                {settings.activeProviderId === provider.id && (
                  <span className="active-badge">● {t('settings.active')}</span>
                )}
              </span>
              <div className="provider-actions">
                <button
                  onClick={() => setActive(provider.id)}
                  className="settings-button"
                  title={t('settings.useTitle')}
                >
                  {t('settings.use')}
                </button>
                <button
                  onClick={() => askRemove(t('confirm.removeProviderTitle', { name: provider.name || provider.baseUrl }), t('confirm.removeProviderDetail'), t('settings.remove'), () => removeProvider(provider.id))}
                  className="settings-button"
                  title={t('settings.removeTitle')}
                >
                  {t('settings.remove')}
                </button>
              </div>
            </div>
            <label className="settings-label">
              {t('settings.name')}
              <input
                type="text"
                className="settings-field"
                value={provider.name}
                onChange={(e) => updateProvider(provider.id, { name: e.target.value })}
              />
            </label>

            <label className="settings-label">
              {t('settings.type')}
              <select
                className="settings-field"
                value={provider.type}
                onChange={(e) => {
                  const type = e.target.value as ProviderType;
                  updateProvider(provider.id, {
                    type,
                    ...(STANDARD_PROVIDER_URLS[type] ? { baseUrl: STANDARD_PROVIDER_URLS[type] } : {})
                  });
                }}
              >
                <option value="OpenAICompatible">OpenAI Compatible</option>
                <option value="OpenAI">OpenAI</option>
                <option value="Anthropic">Anthropic</option>
                <option value="OpenRouter">OpenRouter</option>
                <option value="GoogleGemini">Google Gemini</option>
              </select>
            </label>

            <label className="settings-label">
              {t('settings.baseUrl')}
              <input
                type="text"
                className="settings-field"
                value={provider.baseUrl}
                onChange={(e) => updateProvider(provider.id, { baseUrl: e.target.value })}
              />
            </label>

            <label className="text-xs block">
              {t('settings.apiKey')}
              <input
                type="password"
                className="settings-field"
                value={provider.apiKey}
                onChange={(e) => updateProvider(provider.id, { apiKey: e.target.value })}
              />
            </label>

            <label className="text-xs block">
              {t('settings.model')} {provider.modelContexts?.[provider.model] && <span className="setting-value">{t('settings.contextK', { k: Math.round(provider.modelContexts[provider.model] / 1000) })}</span>}
              <div className="model-picker">
                <input type="text" className="settings-field" list={`models-${provider.id}`} value={provider.model} onChange={(e) => selectModel(provider.id, e.target.value)} />
                <datalist id={`models-${provider.id}`}>
                  {(providerModels[provider.id] || []).map((model) => <option key={model.id} value={model.id} label={model.contextLength ? `${Math.round(model.contextLength / 1000)}K context` : undefined} />)}
                </datalist>
                <button type="button" className="settings-button" disabled={!provider.baseUrl.trim() || providerStatus[provider.id]?.state === 'loading'} onClick={() => { setOpenModelProvider(provider.id); setModelSearch(''); onMessage({ type: 'list-provider-models', provider }); }} title={provider.baseUrl.trim() ? t('settings.loadModelsTitle') : t('settings.enterBaseUrl')}>{t('settings.loadModels')}</button>
              </div>
              {openModelProvider === provider.id && (providerModels[provider.id] || []).length > 0 && <div className="model-list" aria-label={t('settings.availableModels')}>
                <input className="model-search" type="search" value={modelSearch} onChange={(event) => setModelSearch(event.target.value)} placeholder={t('settings.searchModels')} aria-label={t('settings.searchModelsAria')} />
                {providerModels[provider.id].filter((model) => model.id.toLowerCase().includes(modelSearch.trim().toLowerCase())).map((model) => <button type="button" className={`model-option ${provider.model === model.id ? 'model-option-active' : ''}`} key={model.id} onClick={() => { selectModel(provider.id, model.id); setOpenModelProvider(null); }}>
                  <span>{model.id}</span>
                  {model.vision && <small className="model-vision">{t('settings.images')}</small>}
                  {model.contextLength ? <small>{t('settings.contextK', { k: Math.round(model.contextLength / 1000) })}</small> : <small>{t('settings.contextUnknown')}</small>}
                </button>)}
                {providerModels[provider.id].filter((model) => model.id.toLowerCase().includes(modelSearch.trim().toLowerCase())).length === 0 && <span className="model-empty">{t('settings.noMatchingModels')}</span>}
              </div>}
            </label>

            {provider.model.trim() && <label className="text-xs flex items-center space-x-2 cursor-pointer" title={t('settings.acceptsImagesTitle')}>
              <input
                type="checkbox"
                checked={provider.modelVision?.[provider.model] ?? guessVisionFromName(provider.model) ?? false}
                onChange={(e) => updateProvider(provider.id, { modelVision: { ...(provider.modelVision || {}), [provider.model]: e.target.checked } })}
              />
              <span>{t('settings.acceptsImages')}</span>
              <small className="setting-hint">{provider.modelVision?.[provider.model] !== undefined ? t('settings.visionSet') : guessVisionFromName(provider.model) ? t('settings.visionGuessed') : t('settings.visionUnknown')}</small>
            </label>}

            <div className="provider-footer">
              {providerStatus[provider.id] && <span className={`provider-status provider-status-${providerStatus[provider.id].state}`} role="status">
                <i aria-hidden="true" />{providerStatus[provider.id].message}
              </span>}
              <button
                onClick={() => onMessage({ type: 'test-provider', provider })}
                className="settings-button"
                disabled={!provider.baseUrl.trim() || providerStatus[provider.id]?.state === 'loading'}
              >
                {t('settings.testConnection')}
              </button>
            </div>
          </div>
        ))}
        </div>

        {/* Add provider */}
        <button
          onClick={addProvider}
          className="add-provider"
        >
          {t('settings.addProvider')}
        </button>
      </section>

      {/* Permission rules */}
      <section className="settings-category settings-category-permissions" data-active={activeCategory === 'permissions'}>
        <div className="settings-category-heading">
          <span className="settings-category-index">03</span>
          <div><strong>{t('settings.permissionRules')}</strong><small>{t('settings.permissionsHint')}</small></div>
        </div>
        <div className="settings-section-action">
          <div>
            <strong>{t('settings.permissionRules')}</strong>
            <small dangerouslySetInnerHTML={{ __html: t('settings.permissionRulesHint') }} />
          </div>
          <button type="button" className="settings-button" onClick={addPermissionRule}>
            {t('settings.addRule')}
          </button>
        </div>

        <div className="provider-list">
          {(settings.permissionRules || []).map((rule, index) => (
            <div key={index} className="provider-card">
              <label className="text-xs block">
                {t('settings.tool')}
                <input
                  type="text"
                  className="settings-field"
                  placeholder="run_terminal"
                  value={rule.tool}
                  onChange={(e) => updatePermissionRule(index, { tool: e.target.value })}
                />
              </label>

              <label className="text-xs block">
                {t('settings.pattern')}
                <input
                  type="text"
                  className="settings-field"
                  placeholder="npm test* or /^https?:/"
                  value={rule.matcher || ''}
                  onChange={(e) => updatePermissionRule(index, { matcher: e.target.value })}
                />
              </label>

              <div className="provider-actions">
                <select
                  className="settings-field"
                  value={rule.decision}
                  onChange={(e) =>
                    updatePermissionRule(index, { decision: e.target.value as PermissionRule['decision'] })
                  }
                >
                  <option value="ask">{t('settings.ask')}</option>
                  <option value="allow">{t('settings.allow')}</option>
                  <option value="deny">{t('settings.deny')}</option>
                </select>
                <button
                  onClick={() => askRemove(t('confirm.removeRuleTitle'), t('confirm.removeRuleDetail'), t('settings.remove'), () => removePermissionRule(index))}
                  className="settings-button"
                  title={t('settings.removeRuleTitle')}
                >
                  {t('settings.remove')}
                </button>
              </div>
            </div>
          ))}

          {(settings.permissionRules || []).length === 0 && (
            <small className="settings-empty">{t('settings.noPermissionRules')}</small>
          )}
        </div>
      </section>

      {/* MCP Servers */}
      <section className="settings-category settings-category-mcp" data-active={activeCategory === 'mcp'}>
        <div className="settings-category-heading">
          <span className="settings-category-index">04</span>
          <div><strong>{t('settings.mcpServers')}</strong><small>{t('settings.mcpHint')}</small></div>
        </div>
        <div className="settings-section-action">
          <div>
            <strong>{t('settings.mcpServers')}</strong>
            <small>{t('settings.mcpServersHint')}</small>
          </div>
          <button
            type="button"
            className="settings-button"
            title="Add a new MCP server"
            onClick={addMcpServer}
          >
            {t('settings.addServer')}
          </button>
        </div>

        {(settings.mcpServers || []).map((server) => (
          <div key={server.id} className="provider-row">
            <div className="provider-actions">
              <label>{t('settings.mcpName')}<input
                type="text"
                className="settings-field"
                placeholder="github"
                value={server.name}
                onChange={(e) => updateMcpServer(server.id, { name: e.target.value })}
              /></label>
              <label>{t('settings.mcpTarget')}<input
                type="text"
                className="settings-field"
                value={server.url ?? server.command}
                onChange={(e) => updateMcpServer(server.id, /^\s*https?:\/\//i.test(e.target.value) ? { url: e.target.value, command: '' } : { command: e.target.value, url: undefined })}
              /></label>
              {server.url !== undefined ? <label>{t('settings.mcpHeaders')}<DraftField
                multiline
                placeholder="Authorization: Bearer …"
                value={Object.entries(server.headers || {}).map(([k, v]) => `${k}: ${v}`).join('\n')}
                onText={(text) => updateMcpServer(server.id, { headers: parsePairs(text.split('\n'), ':') })}
              /></label> : <>
                <label>{t('settings.mcpArgs')}<DraftField
                  placeholder="-y, @modelcontextprotocol/server-github"
                  value={(server.args || []).join(', ')}
                  onText={(text) => updateMcpServer(server.id, { args: text.split(',').map((a) => a.trim()).filter(Boolean) })}
                /></label>
                <label>{t('settings.mcpEnv')}<DraftField
                  placeholder="KEY=VALUE"
                  value={Object.entries(server.env || {}).map(([k, v]) => `${k}=${v}`).join(', ')}
                  onText={(text) => updateMcpServer(server.id, { env: parsePairs(text.split(','), '=') })}
                /></label>
              </>}
              <label>{t('settings.mcpExposure')}<select
                className="settings-field"
                title={t('settings.mcpExposureHint')}
                value={server.exposure || 'auto'}
                onChange={(e) => updateMcpServer(server.id, { exposure: e.target.value as McpServerConfig['exposure'] })}
              >
                <option value="auto">{t('settings.mcpExposureAuto')}</option>
                <option value="direct">{t('settings.mcpExposureDirect')}</option>
                <option value="deferred">{t('settings.mcpExposureDeferred')}</option>
              </select></label>
              <label className="text-xs flex items-center space-x-2 cursor-pointer">
                <input
                  type="checkbox"
                  checked={server.enabled}
                  onChange={(e) => updateMcpServer(server.id, { enabled: e.target.checked })}
                />
                {t('settings.enabled')}
              </label>
              <button
                type="button"
                className="settings-button"
                title={t('settings.removeServerTitle')}
                onClick={() => askRemove(t('confirm.removeServerTitle', { name: server.name || server.id }), t('confirm.removeServerDetail'), t('settings.remove'), () => removeMcpServer(server.id))}
              >
                {t('settings.remove')}
              </button>
            </div>
          </div>
        ))}

        {(settings.mcpServers || []).length === 0 && (
          <small className="settings-empty">{t('settings.noMcpServers')}</small>
        )}
      </section>

      {/* Global settings */}
      <section className="settings-category settings-category-about" data-active={activeCategory === 'about'}>
        <div className="settings-category-heading">
          <span className="settings-category-index">07</span>
          <div><strong>{t('settings.aboutTitle')}</strong><small>{t('settings.aboutHint')}</small></div>
        </div>
        <div className="about-version">
          <span>{t('about.version')}</span>
          <strong>{updateInfo?.current ?? '…'}</strong>
        </div>
        {updateInfo?.checking && <p className="settings-hint">{t('about.checking')}</p>}
        {updateInfo?.error && <p className="about-error">{updateInfo.error}</p>}
        {updateInfo?.available && updateInfo.latest ? (
          <div className="about-update">
            <strong>{t('about.newVersion', { version: updateInfo.latest.version })}</strong>
            {updateInfo.latest.prerelease && <span className="about-badge">{t('about.prerelease')}</span>}
            {updateInfo.latest.notes && <pre className="about-notes">{updateInfo.latest.notes}</pre>}
          </div>
        ) : updateInfo && !updateInfo.checking && !updateInfo.error && updateInfo.checkedAt ? (
          <p className="settings-hint">{t('about.upToDate')}</p>
        ) : null}
        {updateInfo?.installMessage && <p className="about-message">{updateInfo.installMessage}</p>}
        <div className="settings-section-action about-actions">
          <button type="button" className="settings-button" disabled={updateInfo?.checking} onClick={() => onMessage({ type: 'check-update', force: true })}>{t('about.check')}</button>
          {updateInfo?.available && updateInfo.canInstall && (
            <button type="button" className="settings-button settings-button-primary" disabled={updateInfo.installing} onClick={() => onMessage({ type: 'install-update' })}>
              {updateInfo.installing ? t('about.installing') : t('about.install')}
            </button>
          )}
          <a className="settings-button" href={updateInfo?.releasesUrl || 'https://github.com/dumitruiuga/arzeno-r/releases'} target="_blank" rel="noreferrer">{t('about.releases')}</a>
        </div>
        {updateInfo && !updateInfo.canInstall && updateInfo.installHint && <p className="settings-hint">{updateInfo.installHint}</p>}
      </section>

      <section className="settings-category settings-category-runtime" data-active={activeCategory === 'runtime'}>
        <div className="settings-category-heading">
          <span className="settings-category-index">05</span>
          <div><strong>{t('settings.runtimeTitle')}</strong><small>{t('settings.runtimeHint')}</small></div>
        </div>
        <div className="settings-section-action">
          <div>
            <strong>{t('settings.customAgents')}</strong>
            <small>{t('settings.customAgentsHint')}</small>
          </div>
          <button
            type="button"
            className="settings-button"
            title="Open the .arzeno folder"
            onClick={() => onMessage({ type: 'open-agent-folder' })}
          >
            {t('settings.openFolder')}
          </button>
        </div>

        <div className="settings-group">
          <div className="settings-group-title"><strong>{t('settings.groupExecution')}</strong><small>{t('settings.groupExecutionHint')}</small></div>
        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input
            type="checkbox"
            checked={!!settings.marathonMode}
            onChange={(e) =>
              setSettings((prev) => ({
                ...prev,
                marathonMode: e.target.checked,
                maxIterations: e.target.checked ? Math.max(prev.maxIterations, 1000) : prev.maxIterations
              }))
            }
          />
          <span>{t('settings.marathonMode')}</span>
        </label>
        {settings.marathonMode && (
          <small className="setting-hint setting-hint-block">{t('settings.marathonModeHint')}</small>
        )}
        <label className="text-xs block">
          {t('settings.maxIterations')}
          <NumberField min={1} max={settings.marathonMode ? 1000 : 160} value={settings.maxIterations} onChange={(value) => setSettings((prev) => ({ ...prev, maxIterations: value }))} />
        </label>

        <label className="text-xs block">
          {t('settings.timeout')}
          <NumberField min={1} max={86400} value={settings.timeoutSeconds} onChange={(value) => setSettings((prev) => ({ ...prev, timeoutSeconds: value }))} />
        </label>

        <label className="text-xs block">
          {t('settings.toolTimeout')}
          <NumberField min={0} max={86400} value={settings.toolTimeoutSeconds ?? 600} onChange={(value) => setSettings((prev) => ({ ...prev, toolTimeoutSeconds: value }))} />
          <small className="setting-hint setting-hint-block">{t('settings.toolTimeoutHint')}</small>
        </label>

        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input type="checkbox" checked={Boolean(settings.autoApproveTools)} onChange={(e) => setSettings((prev) => ({ ...prev, autoApproveTools: e.target.checked }))} />
          {t('settings.autoApproveTools')}
        </label>

        <label className="text-xs block">
          {t('settings.sandbox')}
          <select className="settings-field" value={settings.sandbox || 'off'} onChange={(e) => setSettings((prev) => ({ ...prev, sandbox: e.target.value as SandboxMode }))}>
            <option value="off">{t('settings.sandboxOff')}</option>
            <option value="workspace-write">{t('settings.sandboxWorkspace')}</option>
            <option value="read-only">{t('settings.sandboxReadOnly')}</option>
          </select>
          <small className="setting-hint setting-hint-block">{t('settings.sandboxHint')}</small>
        </label>
        </div>

        <div className="settings-group">
          <div className="settings-group-title"><strong>{t('settings.groupContext')}</strong><small>{t('settings.groupContextHint')}</small></div>
        <label className="text-xs block">
          {t('settings.fallbackContext')}
          <NumberField min={4} max={2000} value={settings.maxContextK} onChange={(value) => setSettings((prev) => ({ ...prev, maxContextK: value }))} />
        </label>

        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input type="checkbox" checked={settings.contextCompactionEnabled !== false} onChange={(e) => setSettings((prev) => ({ ...prev, contextCompactionEnabled: e.target.checked }))} />
          {t('settings.compactContextEnabled')}
        </label>
        <small className="setting-hint setting-hint-block">{t('settings.compactContextEnabledHint')}</small>

        <label className="text-xs block">
          {t('settings.compactContextStrategy')}
          <select className="settings-field" value={settings.contextCompactionStrategy || 'clear'} onChange={(e) => setSettings((prev) => ({ ...prev, contextCompactionStrategy: e.target.value as 'clear' | 'drop' }))}>
            <option value="clear">{t('settings.strategyClear')}</option>
            <option value="drop">{t('settings.strategyDrop')}</option>
          </select>
          <small className="setting-hint setting-hint-block">{t('settings.compactContextStrategyHint')}</small>
        </label>

        <label className="text-xs block">
          {t('settings.keepRecentMessages')}
          <NumberField min={2} max={64} value={settings.keepRecentMessages ?? 8} onChange={(value) => setSettings((prev) => ({ ...prev, keepRecentMessages: value }))} />
          <small className="setting-hint setting-hint-block">{t('settings.keepRecentMessagesHint')}</small>
        </label>

        <label className="text-xs block">
          {t('settings.compactContext')}
          <NumberField min={50} max={95} value={Math.round(settings.contextCompactionThreshold * 100)} onChange={(value) => setSettings((prev) => ({ ...prev, contextCompactionThreshold: value / 100 }))} />
        </label>

        <label className="text-xs block">
          {t('settings.spillThreshold')}
          <NumberField min={0} max={1000000} value={settings.spillThresholdChars ?? 30000} onChange={(value) => setSettings((prev) => ({ ...prev, spillThresholdChars: value }))} />
          <small className="setting-hint setting-hint-block">{t('settings.spillThresholdHint')}</small>
        </label>

        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input type="checkbox" checked={settings.compactToolOutput !== false} onChange={(e) => setSettings((prev) => ({ ...prev, compactToolOutput: e.target.checked }))} />
          {t('settings.compactToolOutput')}
        </label>
        <small className="setting-hint setting-hint-block">{t('settings.compactToolOutputHint')}</small>

        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input type="checkbox" checked={settings.capToolRound !== false} onChange={(e) => setSettings((prev) => ({ ...prev, capToolRound: e.target.checked }))} />
          {t('settings.capToolRound')}
        </label>
        <small className="setting-hint setting-hint-block">{t('settings.capToolRoundHint')}</small>

        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input type="checkbox" checked={settings.deferRareTools !== false} onChange={(e) => setSettings((prev) => ({ ...prev, deferRareTools: e.target.checked }))} />
          {t('settings.deferRareTools')}
        </label>
        <small className="setting-hint setting-hint-block">{t('settings.deferRareToolsHint')}</small>

        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input type="checkbox" checked={settings.scrubShellEnvironment === true} onChange={(e) => setSettings((prev) => ({ ...prev, scrubShellEnvironment: e.target.checked }))} />
          {t('settings.scrubShellEnvironment')}
        </label>
        <small className="setting-hint setting-hint-block">{t('settings.scrubShellEnvironmentHint')}</small>

        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input type="checkbox" checked={settings.turnSnapshots !== false} onChange={(e) => setSettings((prev) => ({ ...prev, turnSnapshots: e.target.checked }))} />
          {t('settings.turnSnapshots')}
        </label>
        <small className="setting-hint setting-hint-block">{t('settings.turnSnapshotsHint')}</small>
        </div>

        <div className="settings-group">
          <div className="settings-group-title"><strong>{t('settings.groupModel')}</strong><small>{t('settings.groupModelHint')}</small></div>
        <label className="text-xs block">
          {t('settings.temperature')} <span className="setting-value">{settings.temperature.toFixed(2)}</span>
          <input
            type="range"
            min="0"
            max="2"
            step="0.05"
            value={settings.temperature}
            onChange={(e) => setSettings((prev) => ({ ...prev, temperature: Number(e.target.value) }))}
          />
        </label>

        <label className="text-xs block">
          {t('settings.repeatPenalty')} <span className="setting-value">{settings.repeatPenalty.toFixed(2)}</span>
          <input
            type="range"
            min="0.8"
            max="2"
            step="0.05"
            value={settings.repeatPenalty}
            onChange={(e) => setSettings((prev) => ({ ...prev, repeatPenalty: Number(e.target.value) }))}
          />
        </label>

        <label className="text-xs block">
          {t('settings.reasoning')}
          <select
            className="settings-field"
            value={settings.reasoning || 'auto'}
            onChange={(e) => setSettings((prev) => ({ ...prev, reasoning: e.target.value as ReasoningMode }))}
          >
            <option value="auto">{t('settings.reasoningAuto')}</option>
            <option value="off">{t('settings.reasoningOff')}</option>
            <option value="low">{t('settings.reasoningLow')}</option>
            <option value="medium">{t('settings.reasoningMedium')}</option>
            <option value="high">{t('settings.reasoningHigh')}</option>
            <option value="xhigh">{t('settings.reasoningXhigh')}</option>
          </select>
          <small className="setting-hint setting-hint-block">{t('settings.reasoningHint')} {t('settings.reasoningNote')}</small>
        </label>

        <label className="text-xs flex items-center space-x-2 cursor-pointer">
          <input
            type="checkbox"
            checked={settings.streamResponses}
            onChange={(e) =>
              setSettings((prev) => ({ ...prev, streamResponses: e.target.checked }))
            }
          />
          {t('settings.streamResponses')}
        </label>
        </div>

        <div className="settings-group">
          <div className="settings-group-title"><strong>{t('settings.groupSearch')}</strong><small>{t('settings.groupSearchHint')}</small></div>
        <label className="text-xs block">
          {t('settings.searchProvider')}
          <select className="settings-field" value={settings.webSearch?.provider || 'duckduckgo'} onChange={(e) => setSettings((prev) => ({ ...prev, webSearch: { ...prev.webSearch, provider: e.target.value as WebSearchProvider } }))}>
            <option value="duckduckgo">DuckDuckGo</option>
            <option value="searxng">SearXNG</option>
            <option value="brave">Brave</option>
            <option value="tavily">Tavily</option>
          </select>
        </label>
        {settings.webSearch?.provider === 'searxng' && (
          <label className="text-xs block">
            {t('settings.searxngUrl')}
            <input className="settings-field" value={settings.webSearch.url || ''} placeholder="https://searx.example.org" onChange={(e) => setSettings((prev) => ({ ...prev, webSearch: { ...(prev.webSearch as WebSearchConfig), url: e.target.value } }))} />
          </label>
        )}
        {(settings.webSearch?.provider === 'brave' || settings.webSearch?.provider === 'tavily') && (
          <label className="text-xs block">
            {t('settings.searchKeyEnv')}
            <input className="settings-field" value={settings.webSearch.apiKeyEnv || ''} placeholder={settings.webSearch.provider === 'brave' ? 'BRAVE_API_KEY' : 'TAVILY_API_KEY'} onChange={(e) => setSettings((prev) => ({ ...prev, webSearch: { ...(prev.webSearch as WebSearchConfig), apiKeyEnv: e.target.value } }))} />
            <small className="setting-hint setting-hint-block">{t('settings.searchKeyEnvHint')}</small>
          </label>
        )}
        </div>

        <div className="settings-group">
          <div className="settings-group-title"><strong>{t('settings.groupPrivacy')}</strong><small>{t('settings.groupPrivacyHint')}</small></div>
          <label className="text-xs flex items-center space-x-2 cursor-pointer">
            <input type="checkbox" checked={redaction.enabled} onChange={(e) => setRedaction({ enabled: e.target.checked })} />
            {t('settings.redactionEnabled')}
          </label>
          <label className="text-xs flex items-center space-x-2 cursor-pointer">
            <input type="checkbox" checked={redaction.externalOnly} disabled={!redaction.enabled} onChange={(e) => setRedaction({ externalOnly: e.target.checked })} />
            {t('settings.redactionExternalOnly')}
          </label>
          <small className="setting-hint setting-hint-block">{t('settings.redactionExternalOnlyHint')}</small>
          <div className="settings-checks">
            {REDACTION_CATEGORIES.map((category) => (
              <label key={category} className="text-xs flex items-center space-x-2 cursor-pointer">
                <input type="checkbox" checked={redaction.categories[category]} disabled={!redaction.enabled} onChange={(e) => setRedaction({ categories: { ...redaction.categories, [category]: e.target.checked } })} />
                {t(`settings.redaction.${category}`)}
              </label>
            ))}
          </div>
          <label className="text-xs block">
            {t('settings.redactionCustom')}
            <textarea className="settings-field settings-json" rows={4} spellCheck={false} disabled={!redaction.enabled} value={redaction.customPatterns.join('\n')} placeholder="ClientCorp&#10;/srv-\d+/" onChange={(e) => setRedaction({ customPatterns: e.target.value.split('\n') })} />
          </label>
          <small className="setting-hint setting-hint-block">{t('settings.redactionCustomHint')}</small>
          <Examples title={t('settings.examplesAdd')} items={REDACTION_EXAMPLES} onPick={(value) => setRedaction({ customPatterns: [...redaction.customPatterns.filter((line) => line.trim() && line !== value), value] })} />
        </div>

        <div className="settings-group">
          <div className="settings-group-title"><strong>{t('settings.groupAdvanced')}</strong><small>{t('settings.groupAdvancedHint')}</small></div>
        <JsonSetting label={t('settings.hooksJson')} hint={t('settings.hooksJsonHint')} invalid={t('settings.jsonInvalid')} examples={HOOK_EXAMPLES} examplesTitle={t('settings.examples')} value={settings.hooks || {}} onValid={(value) => setSettings((prev) => ({ ...prev, hooks: value }))} />
        <JsonSetting label={t('settings.lspJson')} hint={t('settings.lspJsonHint')} invalid={t('settings.jsonInvalid')} examples={LSP_EXAMPLES} examplesTitle={t('settings.examples')} value={settings.lspServers || {}} onValid={(value) => setSettings((prev) => ({ ...prev, lspServers: value }))} />
        </div>
      </section>

      </div>
      </div>

      <ConfirmModal request={confirmRequest} cancelLabel={t('app.cancel')} onClose={() => setConfirmRequest(null)} />

      <div className="settings-foot">
        {unsaved && <span role="status">● {t('settings.unsaved')}</span>}
        <button type="button" className="settings-button" onClick={close}>{t('settings.close')}</button>
        <button type="button" className="btn btn-primary" disabled={!unsaved} onClick={applySettings}>{t('settings.saveSettings')}</button>
      </div>
    </div>
  );
};