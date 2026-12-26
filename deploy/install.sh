#!/bin/sh
# Installs or updates news-feed as a systemd service. Run as root from the
# repository, after building as your own user with `cargo build --release`:
#
#   sudo deploy/install.sh                  binary and units only
#   sudo deploy/install.sh CONFIG           also install CONFIG as the service's config
#   sudo deploy/install.sh CONFIG --enable  also start the hourly timer
#
# Rerun it after rebuilding or after editing your config. CONFIG is checked
# (as you, with `news-feed check-config`) before it replaces the installed one.
set -eu

die() { echo "install.sh: $*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || die "run with sudo"
repo=$(cd "$(dirname "$0")/.." && pwd)
binary="$repo/target/release/news-feed"
[ -x "$binary" ] || die "no release build; run 'cargo build --release' as yourself first"

config=""
enable=no
for arg in "$@"; do
    case "$arg" in
        --enable) enable=yes ;;
        -*) die "unknown option $arg" ;;
        *) [ -z "$config" ] || die "more than one config given"; config=$arg ;;
    esac
done

install -m 755 "$binary" /usr/local/bin/news-feed
echo "installed /usr/local/bin/news-feed"

if [ -n "$config" ]; then
    [ -f "$config" ] || die "$config is not a file"
    # Validate as the file's owner: news-feed refuses configs owned by
    # another user, and root should not be the one parsing it first.
    owner=$(stat -c %U "$config")
    runuser -u "$owner" -- /usr/local/bin/news-feed --config "$config" check-config >/dev/null \
        || die "$config failed check-config; fix it and rerun"
    if grep -q '"YOUR_' "$config"; then
        [ "$enable" = no ] || die "$config still has YOUR_... placeholders; not enabling the timer"
        echo "warning: $config still has YOUR_... placeholders" >&2
    fi
    install -d -m 700 -o root -g root /etc/news-feed
    install -m 600 -o root -g root "$config" /etc/news-feed/config.toml
    echo "installed /etc/news-feed/config.toml"
elif [ "$enable" = yes ]; then
    [ -f /etc/news-feed/config.toml ] || die "no config installed; pass CONFIG"
fi

install -m 644 "$repo/deploy/news-feed.service" "$repo/deploy/news-feed.timer" /etc/systemd/system/
systemctl daemon-reload
echo "installed news-feed.service and news-feed.timer"

if [ "$enable" = yes ]; then
    systemctl enable --now news-feed.timer
    systemctl list-timers news-feed.timer --no-pager
else
    echo "timer not enabled. Test with: systemctl start news-feed.service && journalctl -u news-feed -e"
    echo "then enable with: systemctl enable --now news-feed.timer"
fi
