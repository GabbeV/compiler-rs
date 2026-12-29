---
"@astrojs/compiler-binding": patch
"@astrojs/compiler-rs": patch
---

Improves source maps for frontmatter and template expressions and preserves JavaScript syntax such as getters and sparse arrays when compiling Astro templates.

Maps generated runtime calls to component names and dynamic attributes. JavaScript source maps omit individual positions inside static HTML, including inline script text.
