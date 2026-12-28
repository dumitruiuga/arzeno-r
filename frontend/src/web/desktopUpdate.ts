import type { UpdateInfo } from '../types';

/** What the desktop app's preload script offers, where its copy can replace itself. */
declare global {
  interface Window {
    arzenoDesktop?: { installUpdate(): Promise<string> };
  }
}

/**
 * The server checks for new versions but cannot replace the app around it. Inside the desktop app this marks the
 * server's answer as installable and hands the install button to the app; in a browser it changes nothing.
 */
export function desktopUpdate(toApp: (message: unknown) => void) {
  let info: UpdateInfo | undefined;
  const show = (changes: Partial<UpdateInfo>) => {
    if (!info) return;
    info = { ...info, ...changes };
    toApp({ type: 'update-info', info });
  };
  return {
    fromServer(message: unknown): unknown {
      const update = message as { type?: string; info?: UpdateInfo };
      if (!window.arzenoDesktop || update?.type !== 'update-info' || !update.info) return message;
      info = { ...update.info, canInstall: true, installing: info?.installing, installMessage: info?.installMessage };
      return { ...update, info };
    },
    /** True when the message was dealt with here and must not go to the server. */
    fromApp(message: { type: string }): boolean {
      const desktop = window.arzenoDesktop;
      if (!desktop || message.type !== 'install-update') return false;
      show({ installing: true, installMessage: undefined });
      desktop.installUpdate().then(
        (installMessage) => show({ installing: false, installMessage }),
        (error: Error) => show({ installing: false, installMessage: error.message })
      );
      return true;
    }
  };
}
