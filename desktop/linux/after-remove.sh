#!/bin/bash
# Runs as root after the .deb is removed (also during an upgrade, before the new version's after-install).

# Delete the link to the binary
if type update-alternatives >/dev/null 2>&1; then
    update-alternatives --remove '${executable}' '/usr/bin/${executable}'
else
    rm -f '/usr/bin/${executable}'
fi

# The AppArmor profile that after-install added for Chromium's sandbox.
if [ -f '/etc/apparmor.d/${executable}' ]; then
    if hash apparmor_parser 2>/dev/null; then
        apparmor_parser --remove '/etc/apparmor.d/${executable}' 2>/dev/null || true
    fi
    rm -f '/etc/apparmor.d/${executable}'
fi
