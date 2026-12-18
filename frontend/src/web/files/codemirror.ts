import { basicSetup } from 'codemirror';
import { indentWithTab } from '@codemirror/commands';
import { LanguageDescription, syntaxHighlighting } from '@codemirror/language';
import { languages } from '@codemirror/language-data';
import { MergeView } from '@codemirror/merge';
import { Annotation, Compartment, EditorState, Extension, StateEffect } from '@codemirror/state';
import { EditorView, keymap, ViewUpdate } from '@codemirror/view';
import { oneDarkHighlightStyle } from '@codemirror/theme-one-dark';

/**
 * CodeMirror 6 for the built-in editor, loaded only when the first file opens. One view shows the active tab; every
 * tab keeps its own EditorState (text, undo history, selection), swapped in and out of the view.
 */

/** Marks a change that came from the disk (a reload), so it does not make the tab "modified". */
const fromDisk = Annotation.define<boolean>();

export interface CursorInfo {
  line: number;
  column: number;
  selection: string;
  selectionStartLine: number;
  selectionEndLine: number;
  visibleStartLine: number;
  visibleEndLine: number;
}

export interface EditorCallbacks {
  onChange(id: string): void;
  onSave(id: string): void;
  onFormat(id: string): void;
  onCursor(id: string, info: CursorInfo): void;
}

export interface EditorHandle {
  /** Shows a tab, creating its state from `content` the first time. */
  show(id: string, content: string, options: { filename: string; readOnly: boolean }): void;
  /** Replaces a tab's text (reload from disk), keeping the cursor where possible. */
  replace(id: string, content: string): void;
  setReadOnly(id: string, readOnly: boolean): void;
  content(id: string): string | undefined;
  /** Replaces the whole text as an edit (the tab becomes modified, and Ctrl+Z brings the old text back). */
  edit(id: string, content: string): void;
  close(id: string): void;
  goToLine(line: number): void;
  focus(): void;
  destroy(): void;
}

function isDark(): boolean {
  return document.documentElement.dataset.theme !== 'light';
}

/** Colours from the chat UI's tokens, so the editor follows the light and dark themes. */
function theme(): Extension {
  return [
    EditorView.theme({
      '&': { height: '100%', backgroundColor: 'var(--bg)', color: 'var(--text)', fontSize: '13px' },
      '.cm-scroller': { fontFamily: 'var(--mono)', lineHeight: '1.55' },
      '.cm-gutters': { backgroundColor: 'var(--surface)', color: 'var(--text-3, var(--text-2))', border: 'none', borderRight: '1px solid var(--border)' },
      '.cm-activeLine': { backgroundColor: 'color-mix(in srgb, var(--text) 4%, transparent)' },
      '.cm-activeLineGutter': { backgroundColor: 'color-mix(in srgb, var(--text) 6%, transparent)', color: 'var(--text)' },
      '&.cm-focused .cm-selectionBackground, .cm-selectionBackground, .cm-content ::selection': { backgroundColor: 'color-mix(in srgb, var(--accent) 30%, transparent) !important' },
      '.cm-cursor, .cm-dropCursor': { borderLeftColor: 'var(--accent)' },
      '.cm-panels': { backgroundColor: 'var(--surface-2)', color: 'var(--text)' },
      '.cm-searchMatch': { backgroundColor: 'color-mix(in srgb, var(--yellow) 30%, transparent)' },
      '.cm-tooltip': { backgroundColor: 'var(--surface-2)', border: '1px solid var(--border-strong)' }
    }, { dark: isDark() }),
    ...(isDark() ? [syntaxHighlighting(oneDarkHighlightStyle)] : [])
  ];
}

async function languageFor(filename: string): Promise<Extension | undefined> {
  const description = LanguageDescription.matchFilename(languages, filename);
  if (!description) return undefined;
  try {
    return await description.load();
  } catch {
    return undefined;
  }
}

export function createEditor(parent: HTMLElement, callbacks: EditorCallbacks): EditorHandle {
  const states = new Map<string, EditorState>();
  const language = new Map<string, Compartment>();
  const editable = new Map<string, Compartment>();
  let current: string | undefined;

  const cursorInfo = (view: EditorView): CursorInfo => {
    const { main } = view.state.selection;
    const line = view.state.doc.lineAt(main.head);
    const visible = view.visibleRanges[0];
    return {
      line: line.number,
      column: main.head - line.from + 1,
      selection: view.state.sliceDoc(main.from, main.to).slice(0, 100_000),
      selectionStartLine: view.state.doc.lineAt(main.from).number,
      selectionEndLine: view.state.doc.lineAt(main.to).number,
      visibleStartLine: visible ? view.state.doc.lineAt(visible.from).number : line.number,
      visibleEndLine: visible ? view.state.doc.lineAt(visible.to).number : line.number
    };
  };

  const listener = EditorView.updateListener.of((update: ViewUpdate) => {
    if (!current) return;
    if (update.docChanged && update.transactions.some((transaction) => !transaction.annotation(fromDisk))) callbacks.onChange(current);
    if (update.docChanged || update.selectionSet || update.viewportChanged) callbacks.onCursor(current, cursorInfo(update.view));
  });

  const save = keymap.of([
    { key: 'Mod-s', preventDefault: true, run: () => { if (current) callbacks.onSave(current); return true; } },
    { key: 'Shift-Alt-f', preventDefault: true, run: () => { if (current) callbacks.onFormat(current); return true; } }
  ]);

  const makeState = (id: string, content: string, filename: string, readOnly: boolean): EditorState => {
    const languageSlot = new Compartment();
    const editableSlot = new Compartment();
    language.set(id, languageSlot);
    editable.set(id, editableSlot);
    void languageFor(filename).then((support) => {
      if (!support) return;
      const effects = languageSlot.reconfigure(support);
      if (current === id) view.dispatch({ effects });
      else if (states.has(id)) states.set(id, states.get(id)!.update({ effects }).state);
    });
    return EditorState.create({
      doc: content,
      extensions: [
        save,
        basicSetup,
        keymap.of([indentWithTab]),
        theme(),
        listener,
        languageSlot.of([]),
        editableSlot.of(readOnlyExtension(readOnly))
      ]
    });
  };

  const view = new EditorView({ parent, state: EditorState.create({ doc: '' }) });

  return {
    show(id, content, options) {
      if (current && current !== id) states.set(current, view.state);
      if (!states.has(id)) states.set(id, makeState(id, content, options.filename, options.readOnly));
      current = id;
      view.setState(states.get(id)!);
    },
    replace(id, content) {
      const apply = (state: EditorState) => {
        const head = Math.min(state.selection.main.head, content.length);
        return state.update({ changes: { from: 0, to: state.doc.length, insert: content }, selection: { anchor: head }, annotations: fromDisk.of(true) });
      };
      if (current === id) view.dispatch(apply(view.state));
      else if (states.has(id)) states.set(id, apply(states.get(id)!).state);
    },
    setReadOnly(id, readOnly) {
      const slot = editable.get(id);
      if (!slot) return;
      const effects = slot.reconfigure(readOnlyExtension(readOnly));
      if (current === id) view.dispatch({ effects });
      else if (states.has(id)) states.set(id, states.get(id)!.update({ effects }).state);
    },
    edit(id, content) {
      if (current !== id) return;
      const head = Math.min(view.state.selection.main.head, content.length);
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: content }, selection: { anchor: head }, userEvent: 'input.replace' });
    },
    content(id) {
      if (current === id) return view.state.doc.toString();
      return states.get(id)?.doc.toString();
    },
    close(id) {
      states.delete(id);
      language.delete(id);
      editable.delete(id);
      if (current === id) {
        current = undefined;
        view.setState(EditorState.create({ doc: '' }));
      }
    },
    goToLine(line) {
      const target = view.state.doc.line(Math.max(1, Math.min(line, view.state.doc.lines)));
      view.dispatch({ selection: { anchor: target.from }, effects: EditorView.scrollIntoView(target.from, { y: 'center' }) });
    },
    focus() {
      view.focus();
    },
    destroy() {
      view.destroy();
    }
  };
}

function readOnlyExtension(readOnly: boolean): Extension {
  return readOnly ? [EditorState.readOnly.of(true), EditorView.editable.of(false)] : [];
}

export interface MergeHandle {
  /** Your version after any edits made in the comparison. */
  mine(): string;
  destroy(): void;
}

/** Side by side: your unsaved text (editable, left) and the version on disk (right). */
export function createMerge(parent: HTMLElement, mine: string, disk: string, filename: string): MergeHandle {
  const shared = [basicSetup, theme(), EditorView.theme({ '&': { height: 'auto' } })];
  const view = new MergeView({
    a: { doc: mine, extensions: shared },
    b: { doc: disk, extensions: [...shared, EditorState.readOnly.of(true), EditorView.editable.of(false)] },
    parent,
    collapseUnchanged: { margin: 3, minSize: 6 }
  });
  void languageFor(filename).then((support) => {
    if (!support) return;
    view.a.dispatch({ effects: StateEffect.appendConfig.of(support) });
    view.b.dispatch({ effects: StateEffect.appendConfig.of(support) });
  });
  return { mine: () => view.a.state.doc.toString(), destroy: () => view.destroy() };
}
