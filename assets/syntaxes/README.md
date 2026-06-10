# Bundled syntax grammars

These `.sublime-syntax` grammars are bundled into the scry binary at compile time.

Any `*.sublime-syntax` file added here is automatically bundled; no manual `src/syntax.rs` update is required.

You can also add more grammar files here (or in the locations below) to extend language coverage further.

scry loads custom syntaxes from these locations (if present):

- `assets/syntaxes` (relative to the current working directory)
- `.scry/syntaxes` (relative to the current working directory)

Syntactic detection still uses syntect APIs first, then first-line/shebang fallback.
