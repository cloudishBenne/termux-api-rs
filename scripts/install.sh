#!/bin/sh
# Idempotent multi-call symlink installer for termux-api-rs.
#
# Hard protection: NEVER overwrites existing files, scripts, directories, or
# foreign symlinks (e.g. custom ~/.local/bin/termux-tts-speak wrappers) unless
# explicitly opted in via --force-applet <name>.

set -eu

DEFAULT_APPLETS="termux-clipboard-get termux-clipboard-set termux-wake-lock termux-wake-unlock termux-open-url termux-toast termux-notification termux-tts-engines termux-tts-speak termux-vibrate termux-volume termux-brightness"

BIN_DIR="${HOME:-}/.local/bin"
BINARY=""
APPLETS_OVERRIDE=""
DRY_RUN=0
UNINSTALL=0
FORCE_APPLETS=""

usage() {
    cat <<'EOF'
Usage: install.sh [OPTIONS]

Idempotently create or remove multi-call symlinks for termux-api-rs.

Options:
  --bin-dir DIR          Target directory for symlinks (default: ~/.local/bin)
  --binary PATH          Path to termux-api-rs binary (default: <bin-dir>/termux-api-rs)
  --applets "a b ..."    Space-separated applet list (default: query <binary> --list)
  --force-applet NAME    Explicit opt-in to replace an existing file/symlink for NAME (repeatable)
  --dry-run              Print planned actions without modifying the filesystem
  --uninstall            Remove symlinks pointing to termux-api-rs (never removes custom files)
  -h, --help             Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --bin-dir)
            [ "$#" -ge 2 ] || { printf 'install.sh: --bin-dir requires a path\n' >&2; exit 2; }
            BIN_DIR="$2"
            shift 2
            ;;
        --binary)
            [ "$#" -ge 2 ] || { printf 'install.sh: --binary requires a path\n' >&2; exit 2; }
            BINARY="$2"
            shift 2
            ;;
        --applets)
            [ "$#" -ge 2 ] || { printf 'install.sh: --applets requires a list\n' >&2; exit 2; }
            APPLETS_OVERRIDE="$2"
            shift 2
            ;;
        --force-applet)
            [ "$#" -ge 2 ] || { printf 'install.sh: --force-applet requires an applet name\n' >&2; exit 2; }
            FORCE_APPLETS="${FORCE_APPLETS} $2 "
            shift 2
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'install.sh: unknown option: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ -z "$BIN_DIR" ]; then
    printf 'install.sh: --bin-dir or HOME must be set\n' >&2
    exit 2
fi

if [ -z "$BINARY" ]; then
    BINARY="${BIN_DIR}/termux-api-rs"
fi

is_forced() {
    case "$FORCE_APPLETS" in
        *" $1 "*) return 0 ;;
        *) return 1 ;;
    esac
}

validate_applet() {
    case "$1" in
        ""|"."|".."|"termux-api-rs"|*/*)
            printf 'install.sh: invalid applet name: %s\n' "$1" >&2
            exit 2
            ;;
    esac
}

# Compute link target: relative basename if binary lives in BIN_DIR, else full path.
BIN_PARENT="$(dirname "$BINARY")"
BIN_BASE="$(basename "$BINARY")"
if [ "$BIN_PARENT" = "$BIN_DIR" ]; then
    LINK_TARGET="$BIN_BASE"
else
    LINK_TARGET="$BINARY"
fi

# Discover applets from the binary when runnable, otherwise use fallback list.
if [ -n "$APPLETS_OVERRIDE" ]; then
    APPLETS="$APPLETS_OVERRIDE"
elif [ -x "$BINARY" ]; then
    DISCOVERED="$("$BINARY" --list 2>/dev/null || true)"
    if [ -n "$DISCOVERED" ]; then
        APPLETS="$(printf '%s\n' "$DISCOVERED" | tr '\n' ' ')"
    else
        APPLETS="$DEFAULT_APPLETS"
    fi
else
    APPLETS="$DEFAULT_APPLETS"
fi

read_symlink_target() {
    if command -v readlink >/dev/null 2>&1; then
        readlink "$1"
    else
        ls -ld "$1" | sed 's/.* -> //'
    fi
}

is_owned_symlink() {
    dst="$1"
    [ -L "$dst" ] || return 1
    cur="$(read_symlink_target "$dst")"
    if [ "$cur" = "$LINK_TARGET" ] || [ "$cur" = "$BINARY" ]; then
        return 0
    fi
    case "$cur" in
        /*) resolved="$cur" ;;
        *) resolved="${BIN_DIR}/${cur}" ;;
    esac
    if [ "$resolved" = "$BINARY" ]; then
        return 0
    fi
    if command -v readlink >/dev/null 2>&1; then
        c1="$(readlink -f "$resolved" 2>/dev/null || true)"
        c2="$(readlink -f "$BINARY" 2>/dev/null || true)"
        if [ -n "$c1" ] && [ "$c1" = "$c2" ]; then
            return 0
        fi
    fi
    return 1
}

atomic_replace_link() {
    target="$1"
    dst="$2"
    tmp="${BIN_DIR}/.$(basename "$dst").tmp.$$"
    rm -f "$tmp"
    ln -s "$target" "$tmp"
    mv -f "$tmp" "$dst"
}

PREFIX=""
if [ "$DRY_RUN" -eq 1 ]; then
    PREFIX="[dry-run] "
fi

if [ "$UNINSTALL" -eq 0 ] && [ "$DRY_RUN" -eq 0 ]; then
    mkdir -p "$BIN_DIR"
fi

for applet in $APPLETS; do
    validate_applet "$applet"
    dst="${BIN_DIR}/${applet}"

    if [ "$UNINSTALL" -eq 1 ]; then
        if [ ! -e "$dst" ] && [ ! -L "$dst" ]; then
            printf '%sabsent    %s\n' "$PREFIX" "$dst"
        elif is_owned_symlink "$dst"; then
            if [ "$DRY_RUN" -eq 0 ]; then
                rm -f "$dst"
            fi
            printf '%sremove    %s\n' "$PREFIX" "$dst"
        elif [ -L "$dst" ]; then
            cur="$(read_symlink_target "$dst")"
            printf '%sskip      %s: foreign symlink -> %s (preserved)\n' "$PREFIX" "$dst" "$cur"
        elif [ -d "$dst" ]; then
            printf '%sskip      %s: existing directory (preserved)\n' "$PREFIX" "$dst"
        else
            printf '%sskip      %s: existing file/wrapper (preserved)\n' "$PREFIX" "$dst"
        fi
        continue
    fi

    if [ ! -e "$dst" ] && [ ! -L "$dst" ]; then
        if [ "$DRY_RUN" -eq 0 ]; then
            ln -s "$LINK_TARGET" "$dst"
        fi
        printf '%screate    %s -> %s\n' "$PREFIX" "$dst" "$LINK_TARGET"
    elif is_owned_symlink "$dst"; then
        printf '%sunchanged %s\n' "$PREFIX" "$dst"
    elif [ -d "$dst" ] && [ ! -L "$dst" ]; then
        printf '%sskip      %s: existing directory (never overwritten)\n' "$PREFIX" "$dst"
    elif is_forced "$applet"; then
        if [ "$DRY_RUN" -eq 0 ]; then
            atomic_replace_link "$LINK_TARGET" "$dst"
        fi
        printf '%sreplace   %s -> %s (--force-applet)\n' "$PREFIX" "$dst" "$LINK_TARGET"
    elif [ -L "$dst" ]; then
        cur="$(read_symlink_target "$dst")"
        printf '%sskip      %s: foreign symlink -> %s (preserved; pass --force-applet %s to replace)\n' \
            "$PREFIX" "$dst" "$cur" "$applet"
    else
        printf '%sskip      %s: existing file/wrapper preserved (pass --force-applet %s to replace)\n' \
            "$PREFIX" "$dst" "$applet"
    fi
done
