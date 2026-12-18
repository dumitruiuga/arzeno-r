import React from 'react';
import { ShellCard, ToolChip, ToolChipTone } from './ToolChip';
import { IconBot, IconChecklist, IconCheck, IconEye, IconFileMinus, IconFilePlus, IconFolder, IconGlobe, IconLayers, IconPencil, IconPuzzle, IconQuestion, IconSearch, IconSparkles, IconTerminal } from './Icons';
import { useI18n } from './i18n';
import { OpenPath, baseName, folderOf } from './appHelpers';

export const toolMeta = (tool: string, t: (key: string) => string): { label: string; icon: React.ReactNode } => {
  const size = 14;
  if (['read_file', 'read_files', 'get_file_analysis', 'record_file_analysis'].includes(tool)) return { label: t('tool.label.read'), icon: <IconEye size={size} /> };
  if (['write_file', 'write_temp_file', 'create_directory'].includes(tool)) return { label: t('tool.label.write'), icon: <IconFilePlus size={size} /> };
  if (['edit_file', 'multi_replace_string_in_file'].includes(tool)) return { label: t('tool.label.edit'), icon: <IconPencil size={size} /> };
  if (tool === 'delete_file') return { label: t('tool.label.delete'), icon: <IconFileMinus size={size} /> };
  if (['glob', 'list_directory', 'get_project_structure', 'get_file_language'].includes(tool)) return { label: t('tool.label.files'), icon: <IconFolder size={size} /> };
  if (['grep', 'search_code', 'find_symbol_references'].includes(tool)) return { label: t('tool.label.search'), icon: <IconSearch size={size} /> };
  if (['run_terminal', 'run_commands', 'build_project', 'run_tests', 'install_package', 'git_status', 'git_diff', 'shell_output', 'kill_shell'].includes(tool)) return { label: t('tool.label.run'), icon: <IconTerminal size={size} /> };
  if (tool === 'task') return { label: t('tool.label.subagent'), icon: <IconBot size={size} /> };
  if (tool === 'web_fetch') return { label: t('tool.label.fetch'), icon: <IconGlobe size={size} /> };
  if (tool === 'browser') return { label: t('tool.label.browser'), icon: <IconGlobe size={size} /> };
  if (tool === 'ask_user') return { label: t('tool.label.question'), icon: <IconQuestion size={size} /> };
  if (tool === 'todo_write') return { label: t('tool.label.todos'), icon: <IconChecklist size={size} /> };
  if (tool === 'exit_plan_mode') return { label: t('tool.label.plan'), icon: <IconChecklist size={size} /> };
  if (tool.includes('skill')) return { label: t('tool.label.skill'), icon: <IconPuzzle size={size} /> };
  if (tool === 'guidance') return { label: t('tool.label.guidance'), icon: <IconSparkles size={size} /> };
  return { label: tool.replace(/_/g, ' '), icon: <IconLayers size={size} /> };
};

export const parseTodos = (content: string): Array<{ status: 'done' | 'active' | 'pending'; text: string }> | undefined => {
  const lines = content.split('\n').map((line) => line.trim()).filter(Boolean);
  const items = lines.map((line) => {
    const match = line.match(/^\[(x|~| )\]\s+(.*)$/i);
    return match ? { status: match[1].toLowerCase() === 'x' ? 'done' as const : match[1] === '~' ? 'active' as const : 'pending' as const, text: match[2] } : undefined;
  });
  return items.length > 0 && items.every(Boolean) ? items as Array<{ status: 'done' | 'active' | 'pending'; text: string }> : undefined;
};

export const TodoCard: React.FC<{ items: Array<{ status: 'done' | 'active' | 'pending'; text: string }> }> = ({ items }) => {
  const { t } = useI18n();
  const done = items.filter((item) => item.status === 'done').length;
  return <div className="todo-card">
    <div className="todo-head">
      <IconChecklist size={14} />
      <span>{t('todo.title')}</span>
      <span className="todo-count">{done}/{items.length}</span>
      <span className="todo-bar"><span style={{ width: `${items.length ? (done / items.length) * 100 : 0}%` }} /></span>
    </div>
    <ul className="todo-list">
      {items.map((item, index) => <li className={`todo-item todo-${item.status}`} key={`${index}-${item.text}`}>
        <span className="todo-check">{item.status === 'done' ? <IconCheck size={11} strokeWidth={2.5} /> : null}</span>
        <span className="todo-text">{item.text}</span>
      </li>)}
    </ul>
  </div>;
};

export const ToolEntry: React.FC<{ tool: string; content: string; isLatestTodo: boolean; onOpenFile: OpenPath }> = ({ tool, content, isLatestTodo, onOpenFile }) => {
  const { t } = useI18n();
  let body = content;
  const fileMatch = body.match(/^FILE_PATH: ([^\n]+)\n/);
  const filePath = fileMatch?.[1];
  if (fileMatch) body = body.slice(fileMatch[0].length);
  let badge: string | undefined;
  const subAgent = body.match(/^\[sub-agent: ([^\]]+)\]\s*/);
  if (subAgent) { badge = t('tool.label.subagent'); body = body.slice(subAgent[0].length); }
  body = body.replace(/^🧩\s*(?:Skill workflow · )?/u, '').replace(/^Success:\s*/, '');

  const todos = tool === 'todo_write' ? parseTodos(body) : undefined;
  if (todos && isLatestTodo) return <div className="timeline-tool"><TodoCard items={todos} /></div>;

  const isError = /^(?:Error|ERROR)\b/.test(body.trim()) || tool.includes('error');
  const rangeMatch = body.match(/^\s*Lines (\d+)-(\d+) of (\d+)\s*\n/i);
  if (rangeMatch) body = body.slice(rangeMatch[0].length);
  const { label, icon } = toolMeta(tool, t);
  let detail: string;
  let subtitle: string | undefined;
  if (filePath) {
    detail = baseName(filePath);
    subtitle = [folderOf(filePath), rangeMatch ? `${rangeMatch[1]}-${rangeMatch[2]} / ${rangeMatch[3]}` : ''].filter(Boolean).join(' · ') || undefined;
  } else if (body.startsWith('$ ')) {
    // The command (one or more leading "$ " lines) and what it printed: shown together as a shell card.
    const all = body.split('\n');
    let count = 0;
    while (count < all.length && all[count].startsWith('$ ')) count++;
    return <div className="timeline-tool"><ShellCard icon={icon} name={label} command={all.slice(0, count).map((line) => line.slice(2)).join('\n')} output={all.slice(count).join('\n')} isError={isError} /></div>;
  } else if (todos) {
    detail = t('todo.updated', { done: todos.filter((item) => item.status === 'done').length, total: todos.length });
  } else {
    detail = body.split('\n').find((line) => line.trim())?.trim().replace(/^Error:\s*/, '').slice(0, 160) || '';
  }
  const tone: ToolChipTone = isError ? 'error' : 'success';
  return <div className="timeline-tool">
    <ToolChip
      icon={icon}
      name={label}
      detail={detail}
      subtitle={subtitle}
      badge={badge}
      content={body}
      tone={tone}
      lineStart={rangeMatch ? Number(rangeMatch[1]) : undefined}
      onOpenFile={filePath ? () => onOpenFile(filePath) : undefined}
      onOpenPath={onOpenFile}
    />
  </div>;
};

