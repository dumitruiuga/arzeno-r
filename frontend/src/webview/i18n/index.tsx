import React, { createContext, useCallback, useContext, useMemo, useState } from 'react';
import en from './en';
import ro from './ro';
import fr from './fr';
import de from './de';
import hu from './hu';

export type LangCode = 'en' | 'ro' | 'fr' | 'de' | 'hu';

const translations: Record<LangCode, Record<string, string>> = { en, ro, fr, de, hu };

export const LANGUAGE_OPTIONS: { code: LangCode; label: string }[] = [
  { code: 'en', label: 'English' },
  { code: 'ro', label: 'Română' },
  { code: 'fr', label: 'Français' },
  { code: 'de', label: 'Deutsch' },
  { code: 'hu', label: 'Magyar' }
];

export type ThemeMode = 'light' | 'dark' | 'system';

interface I18nContextValue {
  lang: LangCode;
  setLang: (lang: LangCode) => void;
  t: (key: string, vars?: Record<string, string | number>) => string;
  theme: ThemeMode;
  setTheme: (theme: ThemeMode) => void;
}

const I18nContext = createContext<I18nContextValue>({
  lang: 'en',
  setLang: () => undefined,
  t: (key) => key,
  theme: 'system',
  setTheme: () => undefined
});

const LANG_KEY = 'arzeno-lang';
const THEME_KEY = 'arzeno-theme';

function readStored<T>(key: string, fallback: T): T {
  try {
    const raw = localStorage.getItem(key);
    return raw ? (JSON.parse(raw) as T) : fallback;
  } catch {
    return fallback;
  }
}

function detectInitialLang(): LangCode {
  const stored = readStored<LangCode>(LANG_KEY, 'en');
  const supported: LangCode[] = ['en', 'ro', 'fr', 'de', 'hu'];
  if (supported.includes(stored)) return stored;
  // Fall back to browser language prefix
  const nav = (navigator.language || 'en').toLowerCase().slice(0, 2) as LangCode;
  return supported.includes(nav) ? nav : 'en';
}

function detectInitialTheme(): ThemeMode {
  const stored = readStored<ThemeMode>(THEME_KEY, 'system');
  return stored === 'light' || stored === 'dark' ? stored : 'system';
}

export function I18nProvider({ children }: { children: React.ReactNode }) {
  const [lang, setLangState] = useState<LangCode>(detectInitialLang);
  const [theme, setThemeState] = useState<ThemeMode>(detectInitialTheme);

  const setLang = useCallback((next: LangCode) => {
    setLangState(next);
    try {
      localStorage.setItem(LANG_KEY, JSON.stringify(next));
    } catch {
      // ignore storage failures
    }
  }, []);

  const setTheme = useCallback((next: ThemeMode) => {
    setThemeState(next);
    applyThemeToRoot(next);
    try {
      localStorage.setItem(THEME_KEY, JSON.stringify(next));
    } catch {
      // ignore storage failures
    }
  }, []);

  const t = useCallback(
    (key: string, vars?: Record<string, string | number>) => {
      const dict = translations[lang] || translations.en;
      const template = dict[key] ?? translations.en[key] ?? key;
      if (!vars) return template;
      return template.replace(/\{(\w+)\}/g, (match, name: string) => String(vars[name] ?? match));
    },
    [lang]
  );

  const value = useMemo<I18nContextValue>(
    () => ({ lang, setLang, t, theme, setTheme }),
    [lang, setLang, t, theme, setTheme]
  );

  return (
    <I18nContext.Provider value={value}>
      {children}
    </I18nContext.Provider>
  );
}

/** Applies the chosen theme to the document root element. */
export function applyThemeToRoot(theme: ThemeMode) {
  const root = document.documentElement;
  const body = document.body?.classList;
  // VS Code tags the webview body with the active color theme kind; "system" follows VS Code, not the OS.
  const vscodeKind = body?.contains('vscode-light') || body?.contains('vscode-high-contrast-light')
    ? 'light'
    : body?.contains('vscode-dark') || body?.contains('vscode-high-contrast') ? 'dark' : undefined;
  const prefersDark = window.matchMedia('(prefers-color-scheme: dark)').matches;
  const dark = theme === 'dark' || (theme === 'system' && (vscodeKind ? vscodeKind === 'dark' : prefersDark));
  root.dataset.theme = dark ? 'dark' : 'light';
  if (theme === 'system' && vscodeKind) root.dataset.source = 'vscode';
  else delete root.dataset.source;
}

export function useI18n(): I18nContextValue {
  return useContext(I18nContext);
}
