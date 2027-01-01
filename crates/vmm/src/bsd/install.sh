#!/bin/sh
set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "Please run as root: fetch -qo - http://10.0.2.1/bsd | sudo sh" >&2
    exit 1
fi

PYTHON="$(command -v python3 || true)"
if [ -z "$PYTHON" ]; then
    for candidate in /usr/local/bin/python3 /usr/bin/python3; do
        if [ -x "$candidate" ]; then
            PYTHON="$candidate"
            break
        fi
    done
fi
if [ -z "$PYTHON" ]; then
    echo "python3 not found. Install it with: pkg install python3" >&2
    exit 1
fi

DEST="/usr/local/libexec/bluevm-vdagent"
mkdir -p /usr/local/libexec
{
    printf '#!%s\n' "$PYTHON"
    cat <<'BLUEVM_VDAGENT_EOF'
@VDAGENT_PY@
BLUEVM_VDAGENT_EOF
} > "$DEST.tmp"
chmod 0755 "$DEST.tmp"
mv "$DEST.tmp" "$DEST"
echo "Installed $DEST (using $PYTHON)"

if ! kldstat -q -m virtio_console 2>/dev/null && ! kldstat -q -n virtio_console 2>/dev/null; then
    kldload virtio_console 2>/dev/null || echo "Warning: could not load virtio_console module" >&2
fi
if [ -f /boot/loader.conf ]; then
    if ! grep -Eq '^[[:space:]]*virtio_console_load[[:space:]]*=[[:space:]]*"YES"' /boot/loader.conf; then
        printf '\nvirtio_console_load="YES"\n' >> /boot/loader.conf
        echo "Enabled virtio_console_load=\"YES\" in /boot/loader.conf"
    fi
else
    printf 'virtio_console_load="YES"\n' > /boot/loader.conf
    echo "Created /boot/loader.conf with virtio_console_load=\"YES\""
fi

configure_devfs() {
    RULESET="$(sysrc -n devfs_system_ruleset 2>/dev/null || true)"
    RULE_LINES="add path 'ttyV*' mode 0666
add path 'vtcon/*' mode 0666"

    if [ ! -f /etc/devfs.rules ]; then
        : > /etc/devfs.rules
    fi

    if [ -z "$RULESET" ]; then
        RULESET="bluevm"
        if ! grep -Eq '^\[bluevm=[0-9]+\]' /etc/devfs.rules; then
            printf '\n[bluevm=10]\n%s\n' "$RULE_LINES" >> /etc/devfs.rules
        fi
        sysrc devfs_system_ruleset="$RULESET" >/dev/null
    elif grep -Eq "^\[${RULESET}=[0-9]+\]" /etc/devfs.rules; then
        TMP_RULES="/etc/devfs.rules.bluevm.$$"
        awk -v rs="$RULESET" '
            BEGIN { in_sec = 0; has_tty = 0; has_vtcon = 0 }
            function flush_missing() {
                if (!has_tty) print "add path '\''ttyV*'\'' mode 0666"
                if (!has_vtcon) print "add path '\''vtcon/*'\'' mode 0666"
            }
            $0 ~ "^\\[" rs "=[0-9]+\\][[:space:]]*$" {
                in_sec = 1
                print
                next
            }
            in_sec && /^\[.*=[0-9]+\]/ {
                flush_missing()
                in_sec = 0
                print
                next
            }
            in_sec && $0 ~ /ttyV\*/ { has_tty = 1 }
            in_sec && $0 ~ /vtcon\/\*/ { has_vtcon = 1 }
            { print }
            END {
                if (in_sec) flush_missing()
            }
        ' /etc/devfs.rules > "$TMP_RULES"
        mv "$TMP_RULES" /etc/devfs.rules
    else
        # Ruleset is defined only in /etc/defaults/devfs.rules: wrap it without clobbering it.
        NEW_RS="bluevm"
        if ! grep -Eq '^\[bluevm=[0-9]+\]' /etc/devfs.rules; then
            printf '\n[bluevm=99]\nadd include $%s\n%s\n' "$RULESET" "$RULE_LINES" >> /etc/devfs.rules
        fi
        sysrc devfs_system_ruleset="$NEW_RS" >/dev/null
    fi

    service devfs restart 2>/dev/null || true
    chmod 0666 /dev/ttyV* /dev/vtcon/* 2>/dev/null || true
    echo "Configured devfs permissions for /dev/ttyV* and /dev/vtcon/*"
}

configure_devfs

AUTOSTART_DIR="/usr/local/etc/xdg/autostart"
mkdir -p "$AUTOSTART_DIR"
cat > "$AUTOSTART_DIR/bluevm-vdagent.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=BlueVM Clipboard Bridge
Comment=Sync clipboard and receive files from BlueVM over virtio-console
Exec=/usr/local/libexec/bluevm-vdagent
Terminal=false
NoDisplay=true
X-GNOME-Autostart-enabled=true
EOF
chmod 0644 "$AUTOSTART_DIR/bluevm-vdagent.desktop"
echo "Installed $AUTOSTART_DIR/bluevm-vdagent.desktop"

DISP="${DISPLAY:-}"
if [ -z "$DISP" ]; then
    for sock in /tmp/.X11-unix/X*; do
        if [ -S "$sock" ]; then
            num="${sock##*/X}"
            DISP=":$num"
            break
        fi
    done
fi

if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ] && [ -n "$DISP" ]; then
    USER_HOME="$(pw usershow "$SUDO_USER" 2>/dev/null | cut -d: -f9 || true)"
    if [ -z "$USER_HOME" ]; then
        USER_HOME="$(eval echo "~$SUDO_USER")"
    fi
    XAUTH="${XAUTHORITY:-$USER_HOME/.Xauthority}"
    pkill -u "$SUDO_USER" -f '/usr/local/libexec/bluevm-vdagent' 2>/dev/null || true
    rm -f /tmp/bluevm-vdagent.log 2>/dev/null || true
    su -m "$SUDO_USER" -c "env HOME='$USER_HOME' DISPLAY='$DISP' XAUTHORITY='$XAUTH' nohup '$DEST' >/tmp/bluevm-vdagent.log 2>&1 </dev/null &"
    echo "Started bluevm-vdagent for user $SUDO_USER on DISPLAY=$DISP (log: /tmp/bluevm-vdagent.log)"
else
    echo "Log out and log back in (or run $DEST &) inside your desktop session to start clipboard sharing."
fi
