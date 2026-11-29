#!/usr/bin/env python3
"""Sync the current Caelestia scheme to the GitHobotnica user themes directory."""

import argparse
import json
import os
from pathlib import Path
import re
import sys
from tempfile import NamedTemporaryFile
import time


SURFACES = {
    "canvas": "surfaceContainerLowest",
    "panel": "surfaceContainerLow",
    "chrome": "surfaceContainer",
    "raised": "surfaceContainerHigh",
    "input": "surfaceContainerHighest",
}
REQUIRED = {*SURFACES.values(), "outlineVariant", "outline", "primary",
            "onPrimary", "onSurface", "onSurfaceVariant"}
HEX = re.compile(r"#?([0-9a-fA-F]{6})")
LUA_COLOR = re.compile(r'^\s*(\w+)\s*=\s*["\x27](#?[0-9a-fA-F]{6})["\x27],?\s*(?:--.*)?$', re.M)
CONF_COLOR = re.compile(r"^[ \t]*\$(\w+)[ \t]*=[ \t]*(#?[0-9a-fA-F]{6})[ \t]*(?:#.*)?$", re.M)


def xdg(name, default):
    path = Path(os.environ.get(name, ""))
    return path if path.is_absolute() else Path.home() / default


def read_scheme(path):
    source = path.read_text(encoding="utf-8")
    mode = None
    if path.suffix == ".json":
        scheme = json.loads(source)
        if not isinstance(scheme, dict) or not isinstance(scheme.get("colours"), dict):
            raise ValueError("expected a Caelestia scheme with a colours object")
        colors = scheme["colours"]
        mode = scheme.get("mode")
    else:
        pattern = LUA_COLOR if path.suffix == ".lua" else CONF_COLOR
        colors = dict(pattern.findall(source))
    palette = {}
    for key, color in colors.items():
        match = HEX.fullmatch(color) if isinstance(color, str) else None
        if match:
            palette[key] = "#" + match[1].lower()
    missing = REQUIRED - palette.keys()
    if missing:
        raise ValueError(f"missing M3 colors: {', '.join(sorted(missing))}")
    if mode not in ("dark", "light"):
        mode = "dark" if luminance(palette["onSurface"]) > luminance(palette[SURFACES["canvas"]]) else "light"
    return palette, mode


def channels(color):
    return bytes.fromhex(color[1:])


def mix(base, tint, amount):
    return "#" + bytes(round(a + (b - a) * amount)
                       for a, b in zip(channels(base), channels(tint))).hex()


def alpha(color, opacity):
    return f"{color}{round(opacity * 255):02x}"


def luminance(color):
    rgb = [value / 255 for value in channels(color)]
    linear = [value / 12.92 if value <= 0.04045 else ((value + 0.055) / 1.055) ** 2.4
              for value in rgb]
    return sum(value * weight for value, weight in zip(linear, (0.2126, 0.7152, 0.0722)))


def contrast(a, b):
    low, high = sorted((luminance(a), luminance(b)))
    return (high + 0.05) / (low + 0.05)


def readable(color, edge, backgrounds):
    for percent in range(0, 101, 5):
        ink = mix(color, edge, percent / 100)
        if all(contrast(ink, background) >= 4.5 for background in backgrounds):
            return ink
    raise ValueError("scheme backgrounds cannot share a 4.5:1 foreground")


def theme_bundle(palette, mode):
    surface = {key: palette[m3] for key, m3 in SURFACES.items()}
    canvas, chrome, raised, input_bg = (surface[key] for key in ("canvas", "chrome", "raised", "input"))
    fg, muted = palette["onSurface"], palette["onSurfaceVariant"]
    primary, on_primary = palette["primary"], palette["onPrimary"]
    outline = palette["outline"]
    edge = "#ffffff" if mode == "dark" else "#000000"
    button_text = on_primary
    if contrast(button_text, primary) < 4.5:
        text_edge = max(("#000000", "#ffffff"), key=lambda color: contrast(color, primary))
        button_text = readable(button_text, text_edge, (primary,))
    button_edge = "#000000" if luminance(primary) < luminance(button_text) else "#ffffff"
    success = palette.get("success", "#add0b1" if mode == "dark" else "#326343")
    warning = palette.get("warning", "#f1c078" if mode == "dark" else "#805414")
    danger = palette.get("error", "#ffb4ab" if mode == "dark" else "#a82a27")

    hover = mix(canvas, fg, 0.07)
    pressed = mix(canvas, fg, 0.11)
    selected = mix(canvas, primary, 0.13)
    search = mix(canvas, warning, 0.16)
    placeholder = readable(outline, edge, (canvas, input_bg))
    backgrounds = tuple(surface.values())
    foreground = readable(fg, edge, backgrounds)
    secondary = readable(muted, edge, backgrounds)
    accent = readable(primary, edge, (*backgrounds, selected))
    status = {}
    for key, tint in {"info": primary, "success": success, "warning": warning, "danger": danger}.items():
        background = mix(canvas, tint, 0.12)
        status[key] = {
            "foreground": readable(tint, edge, (canvas, chrome, raised, background)),
            "background": background,
            "border": mix(background, tint, 0.42),
        }

    diff = {}
    for key, tint in {"added": success, "removed": danger, "modified": warning}.items():
        washes = {
            "background": mix(canvas, tint, 0.11),
            "word_background": mix(canvas, tint, 0.22),
            "focused_background": mix(canvas, tint, 0.16),
        }
        diff[key] = {"foreground": readable(tint, edge, (canvas, *washes.values())), **washes}

    diff_backgrounds = tuple(
        diff_colors[key] for diff_colors in diff.values()
        for key in ("background", "word_background", "focused_background")
    )
    syntax_backgrounds = (canvas, selected, search, *diff_backgrounds)
    editor_fg = readable(fg, edge, syntax_backgrounds)
    syntax = {}
    for tint, keys in (
        (muted, "comment comment_doc operator punctuation punctuation_bracket punctuation_delimiter"),
        (fg, "variable variable_parameter"),
        (primary, "keyword keyword_control preproc punctuation_special markup_heading markup_link diff_delta"),
        (palette.get("secondary", primary), "function function_method function_special namespace property attribute"),
        (palette.get("tertiary", primary), "constructor label lifetime variable_special variable_builtin"),
        (success, "string text_literal number boolean constant constant_builtin diff_plus"),
        (warning, "string_escape string_special type type_builtin type_interface tag"),
        (danger, "string_regex punctuation_list_marker diff_minus"),
    ):
        ink = readable(tint, edge, syntax_backgrounds)
        syntax.update(dict.fromkeys(keys.split(), ink))

    def button(text, normal, hover, active, border):
        return {
            "text": text, "background": normal, "background_hover": hover, "background_active": active,
            "border": border, "border_hover": border, "border_active": border,
        }

    colors = {
        "surface": surface,
        "foreground": {
            "primary": foreground, "secondary": secondary, "disabled": alpha(muted, 0.62),
            "placeholder": placeholder, "emphasis": foreground,
        },
        "stroke": {"subtle": alpha(outline, 0.20), "default": palette["outlineVariant"], "control": outline},
        "interaction": {
            "hover_overlay": alpha(fg, 0.07), "pressed_overlay": alpha(fg, 0.11),
            "hover_background": hover, "pressed_background": pressed,
            "selected_background": selected, "selected_foreground": readable(fg, edge, (selected,)),
            "selected_indicator": accent, "focus_ring": accent, "focus_background": alpha(primary, 0.12),
        },
        "accent": {"foreground": accent, "solid": primary, "on_solid": button_text, "subtle_background": selected},
        "status": status,
        "editor": {
            "background": canvas, "foreground": editor_fg, "gutter_background": canvas, "line_number": placeholder,
            "cursor": fg, "selection_background": selected, "search_match_background": search,
            "search_match_foreground": readable(warning, edge, (search,)),
            "bracket_match_background": alpha(fg, 0.14),
            "occurrence_highlight_background": alpha(primary, 0.12), "indent_guide": alpha(outline, 0.23),
        },
        "diff": diff,
        "tooltip": {"background": raised, "foreground": readable(fg, edge, (raised,))},
        "scrollbar": {"thumb": alpha(muted, 0.30), "thumb_hover": alpha(muted, 0.42),
                      "thumb_pressed": alpha(muted, 0.52)},
        "notice": {"background": status["warning"]["background"], "border": status["warning"]["border"],
                   "foreground": readable(fg, edge, (status["warning"]["background"],)),
                   "secondary": readable(muted, edge, (status["warning"]["background"],))},
        "interstitial": {
            "text": fg, "muted": muted,
            "primary": button(button_text, primary, mix(primary, button_edge, 0.10),
                              mix(primary, button_edge, 0.18), primary),
            "secondary": button(readable(fg, edge, (raised, hover, pressed)), raised, hover, pressed, outline),
        },
        "shadow": palette.get("shadow", "#000000"),
    }
    theme = {
        "key": "caelestia", "name": "Caelestia", "appearance": mode,
        "colors": colors, "syntax": syntax,
        "radii": {"panel": 12.0, "pill": 999.0, "row": 8.0, "control": 8.0, "popover": 10.0, "window": 12.0},
    }
    return {"schema_version": 2, "name": "Caelestia", "themes": [theme]}


def sync(sources, destination):
    available = []
    errors = []
    for path in sources:
        try:
            available.append((path.stat().st_mtime_ns, path))
        except FileNotFoundError:
            continue
        except OSError as error:
            errors.append(str(error))
    for _, path in sorted(available, key=lambda source: source[0], reverse=True):
        try:
            bundle = theme_bundle(*read_scheme(path))
        except (OSError, ValueError) as error:
            errors.append(f"{path}: {error}")
            continue
        break
    else:
        raise ValueError("; ".join(errors) or "no Caelestia scheme found")

    content = json.dumps(bundle, indent=2) + "\n"
    try:
        if destination.read_text(encoding="utf-8") == content:
            return
    except (FileNotFoundError, UnicodeError):
        pass
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary = NamedTemporaryFile(mode="w", encoding="utf-8", dir=destination.parent, delete=False)
    try:
        with temporary:
            temporary.write(content)
        os.replace(temporary.name, destination)
    finally:
        Path(temporary.name).unlink(missing_ok=True)
    print(f"Updated {destination} from {path}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--watch", action="store_true", help="check for scheme changes every second")
    args = parser.parse_args()
    state = xdg("XDG_STATE_HOME", ".local/state") / "caelestia/scheme.json"
    hypr = xdg("XDG_CONFIG_HOME", ".config") / "hypr/scheme"
    sources = (state, hypr / "current.lua", hypr / "current.conf")
    destination = xdg("XDG_DATA_HOME", ".local/share") / "githobotnica/themes/caelestia.json"
    last_error = None
    try:
        while True:
            try:
                sync(sources, destination)
                last_error = None
            except (OSError, ValueError) as error:
                if str(error) != last_error:
                    print(f"Caelestia theme sync: {error}", file=sys.stderr)
                    last_error = str(error)
                if not args.watch:
                    return 1
            if not args.watch:
                return 0
            time.sleep(1)
    except KeyboardInterrupt:
        return 0


if __name__ == "__main__":
    sys.exit(main())
