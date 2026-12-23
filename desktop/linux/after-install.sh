#!/bin/bash
# Runs as root after the .deb is installed. electron-builder fills in the two macros below; shell variables in this
# file must not use the brace form, which electron-builder would take for a macro.

# The command on the PATH.
if type update-alternatives 2>/dev/null >&1; then
    # Remove previous link if it doesn't use update-alternatives
    if [ -L '/usr/bin/${executable}' -a -e '/usr/bin/${executable}' -a "`readlink '/usr/bin/${executable}'`" != '/etc/alternatives/${executable}' ]; then
        rm -f '/usr/bin/${executable}'
    fi
    update-alternatives --install '/usr/bin/${executable}' '${executable}' '/opt/${sanitizedProductName}/${executable}' 100 || ln -sf '/opt/${sanitizedProductName}/${executable}' '/usr/bin/${executable}'
else
    ln -sf '/opt/${sanitizedProductName}/${executable}' '/usr/bin/${executable}'
fi

# Chromium's sandbox. Ubuntu 23.10 and later let AppArmor refuse user namespaces to unprivileged programs. The stock
# electron-builder script tests them as root, where they always work, so it took the SUID helper away and the app
# could not start for a normal user ("The SUID sandbox helper binary was found, but is not configured correctly").
# Where that restriction exists, an AppArmor profile allows user namespaces for Arzeno only (as VS Code and Chrome
# do); the SUID helper stays as the fallback everywhere.
PROFILE='/etc/apparmor.d/${executable}'
if [ -e /proc/sys/kernel/apparmor_restrict_unprivileged_userns ] && hash apparmor_parser 2>/dev/null; then
    cat > "$PROFILE" <<'PROFILE_END'
abi <abi/4.0>,
include <tunables/global>

profile ${executable} /opt/${sanitizedProductName}/${executable} flags=(unconfined) {
  userns,

  include if exists <local/${executable}>
}
PROFILE_END
    if ! apparmor_parser --replace --write-cache --skip-read-cache "$PROFILE" 2>/dev/null; then
        rm -f "$PROFILE"
    fi
fi
chown root:root '/opt/${sanitizedProductName}/chrome-sandbox' || true
chmod 4755 '/opt/${sanitizedProductName}/chrome-sandbox' || true

if hash update-mime-database 2>/dev/null; then
    update-mime-database /usr/share/mime || true
fi

if hash update-desktop-database 2>/dev/null; then
    update-desktop-database /usr/share/applications || true
fi
