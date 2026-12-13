---
"@biomejs/biome": patch
---

Fixed a bug that allowed workspace responses to exceed the requested diagnostic limit. The workspace still counts errors and warnings omitted from the response.
