"""Inspect Cargo commands and choose profiles for hosted and Jenkins runs."""

import re
import shlex


# shlex treats a hash anywhere in a word as a comment. Shell comments only
# start at a word boundary and consume even a trailing backslash.
_SHELL_PART = re.compile(r"""'[^']*'|"(?:[^"\\]|\\.)*"|\\.|(?<![^\s;&|()])#[^\n]*""", re.S)


def shell_commands(script):
    """Split literal commands without expanding variables or running shell code."""
    script = _SHELL_PART.sub(lambda m: "" if m[0].startswith("#") else m[0], script)
    pending = ""
    for line in script.replace("\\\n", "").splitlines():
        pending += line
        lexer = shlex.shlex(pending, posix=True, punctuation_chars=";&|()")
        lexer.commenters = ""
        lexer.whitespace_split = True
        try:
            tokens = list(lexer)
        except ValueError:
            # Quoted arguments can span more than one logical line.
            pending += "\n"
            continue
        pending = ""
        words = []
        for token in [*tokens, ";"]:
            if re.fullmatch(r"[;&|()]+", token):
                if words:
                    yield words
                words = []
            else:
                words.append(token)
    if pending:
        raise ValueError("Incomplete quoted command in Jenkins catalog")


def cargo_words(words):
    """Normalize prefixes for matching only. Never use this result for execution."""
    i = 0
    while i < len(words) and re.match(r"[A-Za-z_][A-Za-z_0-9]*=", words[i]):
        i += 1
    if words[i:i + 1] == ["env"]:
        i += 1
        while i < len(words) and "=" in words[i]:
            i += 1
    if words[i:i + 1] != ["cargo"]:
        return []
    i += 1
    if i < len(words) and words[i].startswith("+"):
        i += 1
    while i < len(words):
        option = words[i]
        if option in ("--config", "--color", "-Z", "-C"):
            i += 2
        elif (option in ("-q", "--quiet", "--verbose", "--locked", "--offline", "--frozen")
              or re.fullmatch(r"-v+|-Z.+|-C.+|--(?:color|config)=.+", option)):
            i += 1
        else:
            break
    return ["cargo", *words[i:]]


def cargo_commands(script, *, board_check=False):
    for words in shell_commands(script):
        args = cargo_words(words)
        if (board_check and "xtask" in words and "board" in words
                and not (args[1:2] == ["xtask"] and args[3:5] == ["test", "board"])):
            raise ValueError("Unsupported board command prefix")
        if args:
            yield args


def configure_profiles(row, env):
    """Apply per-template Cargo profiles to Jenkins, hosted and local commands."""
    template = row.get("template", row.get("id", ""))
    # Keep the suite command literal so incremental routing can select a single case.
    if template in ("starry-qemu-aarch64", "starry-ktest-aarch64"):
        env["CARGO_PROFILE_RELEASE_LTO"] = "thin"
    if template == "std-tests" or template.startswith("axloader-qemu-"):
        # Keep file/line backtraces without full type information in host test binaries.
        env.setdefault("CARGO_PROFILE_TEST_DEBUG", "line-tables-only")
    board = row.get("board") or "board" in row.get("runs_on", ())
    if (row.get("phase") == "starry" and not board) or template == "sync-lint":
        # Keep dev assertions but avoid generating debug symbols for the host xtask.
        env.setdefault("CARGO_PROFILE_DEV_DEBUG", "0")
