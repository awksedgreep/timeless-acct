#!/bin/sh
# Install timeless-acct as a service and start it: the binary, its user,
# and its unit. The user who ran this through sudo joins the group that
# may watch it.
#
#   cargo build --release              in a source tree; or, unpacked
#                                      from a release, as it is
#   sudo dist/install.sh               install, or upgrade, and start
#   sudo dist/install.sh --uninstall   stop and remove; the store is kept
set -eu

# The unit goes where an administrator's own units do not: what they
# change goes in a drop-in, `systemctl edit timeless-acct`, and an upgrade
# leaves it alone.
unit=/usr/local/lib/systemd/system/timeless-acct.service
old_unit=/etc/systemd/system/timeless-acct.service
man=/usr/local/share/man/man1
bash_completion=/usr/local/share/bash-completion/completions/timeless-acct
zsh_completion=/usr/local/share/zsh/site-functions/_timeless-acct
fish_completion=/usr/local/share/fish/vendor_completions.d/timeless-acct.fish

here=$(cd "$(dirname "$0")" && pwd)
# A release's, beside dist/; or one built from source.
binary=$here/../timeless-acct
[ -x "$binary" ] || binary=$here/../target/release/timeless-acct

if [ "$(id -u)" != 0 ]; then
    echo "as root, please: sudo $0 $*" >&2
    exit 1
fi

if [ "${1:-}" = --uninstall ]; then
    systemctl disable --now timeless-acct 2>/dev/null || true
    rm -f "$unit" "$old_unit" /usr/local/bin/timeless-acct \
        /etc/sysusers.d/timeless-acct.conf \
        "$bash_completion" "$zsh_completion" "$fish_completion" \
        "$man"/timeless-acct.1 "$man"/timeless-acct-*.1
    systemctl daemon-reload
    echo "timeless-acct is stopped and removed."
    echo "Its store is kept in /var/lib/timeless-acct, and its user and group;"
    echo "remove them with: rm -r /var/lib/timeless-acct; userdel timeless-acct"
    if [ -d "$old_unit.d" ]; then
        echo "Its drop-ins are kept in $old_unit.d."
    fi
    exit 0
fi

if [ ! -x "$binary" ]; then
    echo "no binary beside $here or at $binary: run cargo build --release first" >&2
    exit 1
fi

install -Dm 0755 "$binary" /usr/local/bin/timeless-acct
# Its manual, and its completions for each shell, made by the binary.
mkdir -p "$man"
/usr/local/bin/timeless-acct manual "$man"
for shell in bash zsh fish; do
    case $shell in
        bash) to=$bash_completion ;;
        zsh) to=$zsh_completion ;;
        fish) to=$fish_completion ;;
    esac
    mkdir -p "$(dirname "$to")"
    /usr/local/bin/timeless-acct completions $shell > "$to"
done
install -Dm 0644 "$here/timeless-acct.sysusers" /etc/sysusers.d/timeless-acct.conf
systemd-sysusers /etc/sysusers.d/timeless-acct.conf
install -Dm 0644 "$here/timeless-acct.service" "$unit"
# Before 0.3.0 the unit was put in /etc, where it would hide this one.
# It may have been edited, as the docs then said to: it is not removed
# here, but said to be in the way.
if [ -f "$old_unit" ]; then
    echo "$old_unit is an older install's unit, and hides the new one in $unit." >&2
    echo "Put what was changed in it in a drop-in (systemctl edit timeless-acct)," >&2
    echo "then: sudo rm $old_unit && sudo systemctl daemon-reload && sudo systemctl restart timeless-acct" >&2
fi
systemctl daemon-reload
systemctl enable timeless-acct
# Started, or restarted on the new binary if it was running.
systemctl restart timeless-acct
echo "timeless-acct is recording into /var/lib/timeless-acct."

if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
    if id -nG "$SUDO_USER" | tr ' ' '\n' | grep -qx timeless-acct; then
        echo "Watch it with: timeless-acct watch"
    else
        usermod -aG timeless-acct "$SUDO_USER"
        echo "$SUDO_USER may watch it after logging in again: timeless-acct watch"
    fi
fi
