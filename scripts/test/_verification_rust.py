"""Rust source helpers shared by the formal verification checkers."""

import re

from _verification_manifest import CheckError


# Match character literals, but leave lifetimes such as 'a and 'static alone.
_LITERAL = re.compile(
    r'''//|/\*|\b[bc]?r(?P<hashes>\#*)"|[bc]?"'''
    r"|b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\r\n])'"
)
_BLOCK = re.compile(r"/\*|\*/")
_STRING_END = re.compile(r'\\[\s\S]|"')


def mask_rust_literals_and_comments(text: str) -> str:
    """Blank comments and literals without moving source offsets or newlines."""
    chunks = []
    pos = 0
    while token := _LITERAL.search(text, pos):
        end = token.end()
        if token[0] == "//":
            end = text.find("\n", end)
            if end < 0:
                end = len(text)
        elif token[0] == "/*":
            depth = 1
            for delimiter in _BLOCK.finditer(text, end):
                depth += 1 if delimiter[0] == "/*" else -1
                if depth == 0:
                    end = delimiter.end()
                    break
            else:
                raise CheckError("incomplete", "unterminated block comment in Rust source")
        elif token["hashes"] is not None:
            terminator = '"' + token["hashes"]
            close = text.find(terminator, end)
            if close < 0:
                raise CheckError("incomplete", "unterminated raw string in Rust source")
            end = close + len(terminator)
        elif token[0].endswith('"'):
            for delimiter in _STRING_END.finditer(text, end):
                if delimiter[0] == '"':
                    end = delimiter.end()
                    break
            else:
                raise CheckError("incomplete", "unterminated string in Rust source")
        chunks.append(text[pos:token.start()])
        chunks.append(re.sub(r"[^\r\n]+", lambda m: " " * len(m[0]), text[token.start():end]))
        pos = end
    if not chunks:
        return text
    chunks.append(text[pos:])
    return "".join(chunks)
