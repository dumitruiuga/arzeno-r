import React, { useEffect, useMemo, useRef, useState } from 'react';
import { IconExternal, IconFolder, IconSearch, IconTrash, IconX } from './Icons';
import { useI18n } from './i18n';
import { ConversationSearchHit, ProjectSummary, WebviewMessage } from '../types';

/**
 * Search over the saved conversations of every project (title and message text), and the list of projects with
 * history, where a project can be opened or deleted with all its conversations.
 */

export type ConversationSearchTab = 'conversations' | 'projects';

export interface ConversationSearchData {
  query: string;
  results: ConversationSearchHit[];
  projects: ProjectSummary[];
}

/** Lower case without diacritics; same folding as the search itself, so highlights land on what matched. */
const fold = (text: string) => text.normalize('NFD').replace(/[̀-ͯ]/g, '').toLowerCase();

/** Wraps every occurrence of the query words in <mark>. Folding keeps one character per character for Latin text. */
export const Highlight: React.FC<{ text: string; query: string }> = ({ text, query }) => {
  const words = fold(query).split(/\s+/).filter(Boolean);
  if (words.length === 0) return <>{text}</>;
  const folded = fold(text);
  if (folded.length !== text.length) return <>{text}</>;
  const marks = new Array<boolean>(text.length).fill(false);
  for (const word of words) {
    for (let index = folded.indexOf(word); index >= 0; index = folded.indexOf(word, index + word.length)) {
      for (let offset = 0; offset < word.length; offset++) marks[index + offset] = true;
    }
  }
  const parts: React.ReactNode[] = [];
  let start = 0;
  for (let index = 1; index <= text.length; index++) {
    if (index === text.length || marks[index] !== marks[start]) {
      const piece = text.slice(start, index);
      parts.push(marks[start] ? <mark key={start}>{piece}</mark> : piece);
      start = index;
    }
  }
  return <>{parts}</>;
};

const formatDate = (value: number) => value ? new Date(value).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' }) : '';

export const ConversationSearchPanel: React.FC<{
  data?: ConversationSearchData;
  initialTab?: ConversationSearchTab;
  initialProject?: string;
  activeConversationId: string;
  onMessage: (message: WebviewMessage) => void;
  onClose: () => void;
}> = ({ data, initialTab = 'conversations', initialProject = '', activeConversationId, onMessage, onClose }) => {
  const { t } = useI18n();
  const [query, setQuery] = useState(data?.query || '');
  const [tab, setTab] = useState<ConversationSearchTab>(initialTab);
  const [projectFilter, setProjectFilter] = useState(initialProject);
  const [selected, setSelected] = useState(0);
  const [confirmDelete, setConfirmDelete] = useState<ProjectSummary | undefined>();
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);

  useEffect(() => { setTab(initialTab); }, [initialTab]);
  useEffect(() => { setProjectFilter(initialProject); }, [initialProject]);
  useEffect(() => { inputRef.current?.focus(); }, []);
  const send = useRef(onMessage);
  send.current = onMessage;
  useEffect(() => {
    const timer = setTimeout(() => send.current({ type: 'conversation-search', query: query.trim() }), query ? 200 : 0);
    return () => clearTimeout(timer);
  }, [query]);

  const projects = data?.projects || [];
  const results = useMemo(
    () => (data?.results || []).filter((hit) => !projectFilter || hit.workspaceId === projectFilter),
    [data, projectFilter]
  );
  const shownProjects = useMemo(() => {
    const words = fold(query).split(/\s+/).filter(Boolean);
    return projects.filter((project) => words.every((word) => fold(`${project.name} ${project.path || ''}`).includes(word)));
  }, [projects, query]);
  const rowCount = tab === 'conversations' ? results.length : shownProjects.length;
  useEffect(() => { setSelected(0); }, [tab, query, projectFilter]);
  useEffect(() => {
    listRef.current?.querySelector('.convsearch-selected')?.scrollIntoView({ block: 'nearest' });
  }, [selected]);

  const openHit = (hit: ConversationSearchHit) => {
    onMessage({ type: 'conversation-open', workspaceId: hit.workspaceId, conversationId: hit.conversationId, projectPath: hit.projectPath });
    onClose();
  };
  const openProject = (project: ProjectSummary) => {
    if (!project.path || !project.exists || project.active) return;
    onMessage({ type: 'project-switch', path: project.path });
    onClose();
  };

  const onKeyDown = (event: React.KeyboardEvent) => {
    if (event.key === 'Escape') {
      event.preventDefault();
      if (confirmDelete) setConfirmDelete(undefined);
      else onClose();
    } else if (event.key === 'ArrowDown') {
      event.preventDefault();
      setSelected((index) => Math.min(rowCount - 1, index + 1));
    } else if (event.key === 'ArrowUp') {
      event.preventDefault();
      setSelected((index) => Math.max(0, index - 1));
    } else if (event.key === 'Enter' && !confirmDelete) {
      event.preventDefault();
      if (tab === 'conversations' && results[selected]) openHit(results[selected]);
      if (tab === 'projects' && shownProjects[selected]) openProject(shownProjects[selected]);
    } else if (event.key === 'Tab' && event.ctrlKey) {
      event.preventDefault();
      setTab((current) => current === 'conversations' ? 'projects' : 'conversations');
    }
  };

  const loading = !data || data.query !== query.trim();

  return <div className="modal-backdrop convsearch-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }} onKeyDown={onKeyDown}>
    <div className="convsearch" role="dialog" aria-modal="true" aria-label={t('convsearch.title')}>
      <div className="convsearch-input">
        <IconSearch size={16} />
        <input
          ref={inputRef}
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          placeholder={tab === 'conversations' ? t('convsearch.placeholder') : t('convsearch.projectsPlaceholder')}
          aria-label={t('convsearch.title')}
        />
        <kbd>Ctrl ⇧ F</kbd>
        <button type="button" className="icon-btn" onClick={onClose} aria-label={t('convsearch.close')} title={t('convsearch.close')}><IconX size={14} /></button>
      </div>
      <div className="convsearch-toolbar">
        <div className="convsearch-tabs" role="tablist">
          <button type="button" role="tab" aria-selected={tab === 'conversations'} className={tab === 'conversations' ? 'convsearch-tab-on' : ''} onClick={() => setTab('conversations')}>
            {t('convsearch.conversations')}{data && <small>{results.length}</small>}
          </button>
          <button type="button" role="tab" aria-selected={tab === 'projects'} className={tab === 'projects' ? 'convsearch-tab-on' : ''} onClick={() => setTab('projects')}>
            {t('convsearch.projects')}{data && <small>{shownProjects.length}</small>}
          </button>
        </div>
        {tab === 'conversations' && projects.length > 1 && (
          <select className="convsearch-filter" value={projectFilter} onChange={(event) => setProjectFilter(event.target.value)} aria-label={t('convsearch.filter')}>
            <option value="">{t('convsearch.allProjects')}</option>
            {projects.map((project) => <option key={project.workspaceId} value={project.workspaceId}>{project.name}</option>)}
          </select>
        )}
      </div>
      <div className="convsearch-list" ref={listRef} role="listbox">
        {tab === 'conversations' && results.map((hit, index) => {
          const current = hit.conversationId === activeConversationId && projects.find((project) => project.workspaceId === hit.workspaceId)?.active;
          return <button
            type="button"
            role="option"
            aria-selected={index === selected}
            key={`${hit.workspaceId}:${hit.conversationId}`}
            className={`convsearch-hit${index === selected ? ' convsearch-selected' : ''}`}
            onMouseEnter={() => setSelected(index)}
            onClick={() => openHit(hit)}
            disabled={!hit.projectPath && !current}
            title={hit.projectPath ? `${hit.title}\n${hit.projectPath}` : hit.title}
          >
            <span className="convsearch-hit-head">
              <strong><Highlight text={hit.title} query={query} /></strong>
              {current && <span className="convsearch-badge convsearch-badge-accent">{t('convsearch.current')}</span>}
              <span className="convsearch-chip"><IconFolder size={11} />{hit.projectPath ? hit.projectName : t('convsearch.unknownProject')}</span>
            </span>
            {hit.snippet && <span className="convsearch-snippet"><b>{hit.snippetRole === 'user' ? t('convsearch.you') : 'Arzeno'}:</b> <Highlight text={hit.snippet} query={query} /></span>}
            <span className="convsearch-meta">
              {formatDate(hit.updatedAt)}
              {' · '}{t('convsearch.messages', { count: hit.messageCount })}
              {hit.matches > 0 && <>{' · '}{t('convsearch.matches', { count: hit.matches })}</>}
            </span>
          </button>;
        })}
        {tab === 'conversations' && data && results.length === 0 && !loading && (
          <div className="panel-empty">{query.trim() ? t('convsearch.noResults') : t('convsearch.noHistory')}</div>
        )}

        {tab === 'projects' && shownProjects.map((project, index) => (
          <div
            key={project.workspaceId}
            role="option"
            aria-selected={index === selected}
            className={`convsearch-project${index === selected ? ' convsearch-selected' : ''}`}
            onMouseEnter={() => setSelected(index)}
          >
            <IconFolder size={16} />
            <span className="convsearch-project-main">
              <span className="convsearch-hit-head">
                <strong>{project.path ? <Highlight text={project.name} query={query} /> : t('convsearch.unknownProject')}</strong>
                {project.active && <span className="convsearch-badge convsearch-badge-accent">{t('convsearch.onScreen')}</span>}
                {!project.active && project.open && <span className="convsearch-badge">{t('convsearch.open')}</span>}
                {project.working && <span className="convsearch-badge convsearch-badge-working">{t('convsearch.working')}</span>}
                {project.path && !project.exists && <span className="convsearch-badge convsearch-badge-warn">{t('convsearch.missing')}</span>}
              </span>
              {project.path && <span className="convsearch-path" title={project.path}>{project.path}</span>}
              <span className="convsearch-meta">
                {t('convsearch.conversationCount', { count: project.conversations })}
                {project.updatedAt > 0 && <>{' · '}{t('convsearch.lastUsed', { date: formatDate(project.updatedAt) })}</>}
              </span>
            </span>
            <span className="convsearch-project-actions">
              {project.conversations > 0 && (
                <button type="button" className="icon-btn" onClick={() => { setProjectFilter(project.workspaceId); setTab('conversations'); }} title={t('convsearch.showConversations')} aria-label={t('convsearch.showConversations')}><IconSearch size={14} /></button>
              )}
              {project.path && project.exists && !project.active && (
                <button type="button" className="icon-btn" onClick={() => openProject(project)} title={t('convsearch.openProject')} aria-label={t('convsearch.openProject')}><IconExternal size={14} /></button>
              )}
              <button
                type="button"
                className="icon-btn icon-btn-danger"
                onClick={() => setConfirmDelete(project)}
                disabled={project.working}
                title={project.working ? t('convsearch.deleteWorking') : t('convsearch.deleteProject', { name: project.name })}
                aria-label={t('convsearch.deleteProject', { name: project.name })}
              ><IconTrash size={14} /></button>
            </span>
          </div>
        ))}
        {tab === 'projects' && data && shownProjects.length === 0 && <div className="panel-empty">{t('convsearch.noProjects')}</div>}
        {!data && <div className="panel-empty">{t('convsearch.loading')}</div>}
      </div>
      <div className="convsearch-footer">{t('convsearch.hint')}</div>
    </div>

    {confirmDelete && (
      <div className="modal-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) setConfirmDelete(undefined); }}>
        <div className="modal convsearch-confirm" role="alertdialog" aria-modal="true" aria-labelledby="convsearch-delete-title">
          <span className="modal-icon modal-icon-danger"><IconTrash size={16} /></span>
          <strong id="convsearch-delete-title">{t('convsearch.deleteQuestion', { name: confirmDelete.path ? confirmDelete.name : t('convsearch.unknownProject') })}</strong>
          <p className="convsearch-confirm-text">{t('convsearch.deleteDetail', { count: confirmDelete.conversations })}</p>
          {confirmDelete.active && <p className="convsearch-confirm-text">{t('convsearch.deleteActive')}</p>}
          {confirmDelete.path && <p className="convsearch-confirm-path" title={confirmDelete.path}>{confirmDelete.path}</p>}
          <div className="modal-actions">
            <button type="button" className="btn" onClick={() => setConfirmDelete(undefined)} autoFocus>{t('app.cancel')}</button>
            <button type="button" className="btn btn-danger" onClick={() => {
              onMessage({ type: 'project-delete', workspaceId: confirmDelete.workspaceId, projectPath: confirmDelete.path });
              if (projectFilter === confirmDelete.workspaceId) setProjectFilter('');
              setConfirmDelete(undefined);
            }}>{t('convsearch.deleteConfirm')}</button>
          </div>
        </div>
      </div>
    )}
  </div>;
};
