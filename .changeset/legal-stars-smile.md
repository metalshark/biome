---
"@biomejs/biome": patch
---

Fixed an internal error that could occur after `format`, `check`, or `lint` saved a file with `--write --use-server` when the daemon hadn't indexed the file.
