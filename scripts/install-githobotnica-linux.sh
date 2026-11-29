#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: install-githobotnica-linux.sh [--prefix DIR] [--profile release|release-local|debug]
                                     [--build | --binary PATH]
       install-githobotnica-linux.sh [--prefix DIR] --check | --uninstall

Installs into ~/.local by default and uses the release-local profile.
EOF
}

die() {
    printf '%s\n' "$*" >&2
    exit 1
}

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
prefix=$HOME/.local
profile=release-local
binary=
build=false
mode=install

while (( $# )); do
    case $1 in
        --prefix|--profile|--binary)
            [[ -n ${2-} && $2 != --* ]] || die "$1 requires a value"
            case $1 in
                --prefix) prefix=$2 ;;
                --profile) profile=$2 ;;
                --binary) binary=$2 ;;
            esac
            shift 2
            ;;
        --build) build=true; shift ;;
        --check|--uninstall)
            [[ $mode == install ]] || die "--check and --uninstall are mutually exclusive"
            mode=${1#--}
            shift
            ;;
        -h|--help) usage; exit 0 ;;
        *) die "Unknown option: $1 (see --help)" ;;
    esac
done

case $profile in
    release|release-local) cargo_profile=$profile ;;
    debug) cargo_profile=dev ;;
    *) die "Unknown profile: $profile (see --help)" ;;
esac
if $build && [[ -n $binary || $mode != install ]]; then
    die "--build is for installation from Cargo and cannot be combined with --binary"
fi
if [[ -n $binary && $mode != install ]]; then
    die "--binary is for installation only"
fi

[[ $prefix != *[[:cntrl:]]* ]] || die "Prefix cannot contain control characters"
prefix=$(realpath -m -- "$prefix")
[[ $prefix != *[=[:cntrl:]]* ]] || die "Prefix cannot be represented in a desktop Exec field"
installed_binary=${prefix%/}/bin/githobotnica
applications=${prefix%/}/share/applications
desktop=$applications/githobotnica.desktop
hicolor=${prefix%/}/share/icons/hicolor
assets=$repo/crates/githobotnica/assets
icon_sources=(window-icon.png app-icon-48.png app-icon.png logo.svg)
icon_paths=(
    "$hicolor/32x32/apps/githobotnica.png"
    "$hicolor/48x48/apps/githobotnica.png"
    "$hicolor/512x512/apps/githobotnica.png"
    "$hicolor/scalable/apps/githobotnica.svg"
)

desktop_exec() {
    local path=$installed_binary
    # Escape first for Exec quoting, then for desktop-entry string parsing.
    path=${path//\\/\\\\}
    path=${path//\"/\\\"}
    path=${path//\$/\\\$}
    path=${path//\`/\\\`}
    path=${path//\\/\\\\}
    if [[ $path == *%* ]]; then
        # Some launchers look up the first word before expanding percent escapes.
        printf 'Exec=env "%s" %%f\n' "${path//%/%%}"
    else
        printf 'Exec="%s" %%f\n' "$path"
    fi
}

refresh_caches() {
    if [[ -d $hicolor ]] && command -v gtk-update-icon-cache >/dev/null; then
        gtk-update-icon-cache -q -f -t "$hicolor" || true
    fi
    if [[ -d $applications ]] && command -v update-desktop-database >/dev/null; then
        update-desktop-database -q "$applications" || true
    fi
}

case $mode in
    check)
        [[ -f $installed_binary && -x $installed_binary ]] || die "Missing executable: $installed_binary"
        [[ -f $desktop ]] || die "Missing desktop entry: $desktop"
        [[ $(grep '^Exec=' "$desktop") == "$(desktop_exec)" ]] || die "Incorrect Exec in $desktop"
        [[ $(grep '^StartupWMClass=' "$desktop") == StartupWMClass=githobotnica ]] ||
            die "Incorrect StartupWMClass in $desktop"
        [[ $(grep '^Icon=' "$desktop") == Icon=githobotnica ]] || die "Incorrect Icon in $desktop"
        for icon in "${icon_paths[@]}"; do
            [[ -f $icon && -s $icon ]] || die "Missing or empty icon: $icon"
        done
        printf 'GitHobotnica installation verified in %s\n' "$prefix"
        ;;
    uninstall)
        rm -f -- "$installed_binary" "$desktop" "${icon_paths[@]}"
        refresh_caches
        printf 'Uninstalled GitHobotnica from %s\n' "$prefix"
        ;;
    install)
        if $build; then
            (cd "$repo" && cargo build --locked --profile "$cargo_profile" -p githobotnica --target-dir "$repo/target")
        fi
        binary=${binary:-$repo/target/$profile/githobotnica}
        [[ -f $binary && -x $binary ]] || die "Missing executable: $binary (use --build or --binary)"
        if [[ ! $binary -ef $installed_binary ]]; then
            install -Dm755 -- "$binary" "$installed_binary"
        fi
        while IFS= read -r line; do
            case $line in
                Exec=*) desktop_exec ;;
                *) printf '%s\n' "$line" ;;
            esac
        done < "$assets/linux/githobotnica.desktop" | install -Dm644 /dev/stdin "$desktop"
        for i in "${!icon_sources[@]}"; do
            install -Dm644 "$assets/${icon_sources[i]}" "${icon_paths[i]}"
        done
        refresh_caches
        printf 'Installed GitHobotnica in %s\n' "$prefix"
        if pgrep -u "$EUID" -x githobotnica >/dev/null 2>&1; then
            printf '%s\n' 'GitHobotnica is still running. Restart it so Super+G and new launches reach the updated instance.' >&2
        fi
        ;;
esac
