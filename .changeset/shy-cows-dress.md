---
"@biomejs/backend-jsonrpc": major
---

Changed `Category` to accept runtime plugin names. TypeScript clients that assume a closed set of categories must handle unknown strings. Diagnostics can also include a `categoryLink`.
