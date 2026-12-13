---
"@biomejs/biome": minor
---

Added support for dprint schema 3, WebAssembly modules larger than 16 MiB, start functions and restricted WASI imports. Biome preserves embedded code when no formatter is available and switches settings correctly for plugins that keep one configuration at a time. WASI modules declaring at least 128 MiB of initial memory can use up to 1.5 GiB per instance, while other modules retain the 256 MiB limit.
