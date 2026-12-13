//! A configurable dprint plugin written in WAT, for tests of the host and of
//! code that embeds it.

use biome_plugin_types::{Analysis, ConfigIssue, LintInfo};

/// Where the guest's shared buffer starts. The second page of memory.
const SHARED: u32 = 65_536;
/// Where the guest keeps its formatted text. The third page of memory.
const OUTPUT: u32 = 131_072;
/// Where `format` builds the iovec it passes to `env.fd_write`.
const OUTPUT_LEN: u32 = OUTPUT + 4;
const OUTPUT_WRITTEN: u32 = OUTPUT + 8;
/// Where the guest keeps the last file path, override configuration and
/// registered configuration it received, in the last quarter of the third
/// page.
const PATH: u32 = OUTPUT + 49_152;
const OVERRIDE: u32 = OUTPUT + 53_248;
const CONFIG: u32 = OUTPUT + 57_344;
/// Where static strings start.
const STATIC: u32 = 1_024;

/// Builds a test guest in WAT.
///
/// `format` acts on the first byte of the text:
/// - `e` fails with the error text `bad input`
/// - `t` traps
/// - `l` loops forever
/// - `m` grows memory by 125 MiB and traps when that is denied
/// - `s` recurses until the stack overflows
/// - `p` formats normally and leaves the instance broken, so the next call
///   traps
/// - `w` writes the text to stderr through `env.fd_write`, then traps
/// - `x` calls `env.fd_write` with 100 million iovecs
/// - `y` calls `env.fd_write` with one iovec of length `u32::MAX`
/// - `?` returns the file path, the override configuration of the call and
///   the last registered configuration, on three lines. Each must be shorter
///   than 4 KiB, 4 KiB and 8 KiB.
///
/// Any other text is unchanged when it ends in a newline, and gets one
/// appended otherwise. With [`TestGuest::set_suffix`], the suffix takes the
/// place of the newline.
pub struct TestGuest {
    statics: Vec<(String, Vec<u8>)>,
    lint: bool,
    range: bool,
    initial_pages: u32,
}

impl TestGuest {
    /// A dprint plugin without the lint extension.
    pub fn plain() -> Self {
        let mut guest = Self {
            statics: Vec::new(),
            lint: false,
            range: false,
            initial_pages: 3,
        };
        guest.add(
            "info",
            br#"{"name":"test-plugin","version":"1.2.3","configKey":"test","helpUrl":"","configSchemaUrl":"","supportsRangeFormatting":false}"#,
        );
        guest.add("license", b"MIT");
        guest.add("diagnostics", b"[]");
        guest.add("matching", br#"{"fileExtensions":["test"],"fileNames":[]}"#);
        guest.add("resolved", b"{}");
        guest.add("error", b"bad input");
        guest
    }

    /// A plugin with the lint extension. `lint` and `fix_all` report
    /// `analysis` for any non-empty text, `fix_all` returns `fixed\n` and
    /// `debug_tree` returns `Root@0..1`.
    pub fn with_lint(lint_info: &LintInfo, analysis: &Analysis) -> Self {
        let mut guest = Self::plain();
        guest.lint = true;
        guest.add("lint_info", &serde_json::to_vec(lint_info).unwrap());
        guest.add("analysis", &serde_json::to_vec(analysis).unwrap());
        guest.add("fixed", b"fixed\n");
        guest.add("debug", b"Root@0..1");
        guest
    }

    /// Omits the optional fix operation from a lint guest.
    pub fn disable_fixes(&mut self) {
        self.statics.retain(|(name, _)| name != "fixed");
    }

    /// Exports `get_config_issues`, which returns `issues` for every
    /// configuration.
    pub fn set_config_issues(&mut self, issues: &[ConfigIssue]) {
        self.add("config_issues", &serde_json::to_vec(issues).unwrap());
    }

    /// Makes `format` append `suffix` to text that doesn't end with it,
    /// instead of a newline, so tests can tell which plugins formatted a file
    /// and in which order.
    pub fn set_suffix(&mut self, suffix: &[u8]) {
        self.add("suffix", suffix);
    }

    /// Exports `format_range`, which echoes options for `?` and otherwise fails,
    /// so tests can tell whether a range was formatted. The plugin info must
    /// also set `supportsRangeFormatting`.
    pub fn set_range_formatting(&mut self) {
        self.range = true;
    }

    /// Sets the memory the module declares it needs to start, in 64 KiB
    /// pages. The default, and the minimum, is 3.
    pub fn set_initial_pages(&mut self, pages: u32) {
        self.initial_pages = pages.max(3);
    }

    /// Replaces the static result `name`, such as `info` for
    /// `get_plugin_info` or `matching` for `get_config_file_matching`.
    pub fn add(&mut self, name: &str, bytes: &[u8]) {
        self.statics.retain(|(existing, _)| existing != name);
        self.statics.push((name.to_string(), bytes.to_vec()));
    }

    fn statics_layout(&self) -> Vec<(&str, u32, &[u8])> {
        let mut offset = STATIC;
        self.statics
            .iter()
            .map(|(name, bytes)| {
                let entry = (name.as_str(), offset, bytes.as_slice());
                offset += bytes.len() as u32;
                entry
            })
            .collect()
    }

    /// Returns the module as WAT.
    pub fn wat(&self) -> String {
        let layout = self.statics_layout();
        let initial_pages = self.initial_pages;
        let mut data = String::new();
        let mut getters = String::new();
        for (name, offset, bytes) in &layout {
            let escaped: String = bytes.iter().map(|byte| format!("\\{byte:02x}")).collect();
            data.push_str(&format!("  (data (i32.const {offset}) \"{escaped}\")\n"));
            getters.push_str(&format!(
                "  (func $static_{name} (result i32) (call $copy (i32.const {offset}) (i32.const {})))\n",
                bytes.len()
            ));
        }

        let fixes = if self.lint && layout.iter().any(|(name, ..)| *name == "fixed") {
            r#"
  (func (export "fix_all") (param i32) (result i32) (i32.const 1))
  (func (export "get_fixed_text") (result i32) (call $static_fixed))
"#
        } else {
            ""
        };
        let lint = if layout.iter().any(|(name, ..)| *name == "syntax") {
            r#"
  (func (export "biome_plugin_version_1"))
  (func (export "get_syntax_diagnostics") (result i32) (call $static_syntax))
"#
        } else if self.lint {
            r#"
  (func (export "biome_plugin_version_1"))
  (func (export "get_lint_info") (result i32) (call $static_lint_info))
  (func (export "set_lint_request"))
  (func (export "lint") (param i32) (result i32)
    (if (i32.eqz (global.get $len)) (then (return (i32.const 0))))
    (i32.const 1))
  (func (export "get_lint_diagnostics") (result i32) (call $static_analysis))
  (func (export "debug_tree") (param i32) (result i32) (i32.const 1))
  (func (export "get_debug_text") (result i32) (call $static_debug))
"#
        } else {
            ""
        };
        let suffix = layout
            .iter()
            .find(|(name, ..)| *name == "suffix")
            .map(|(_, offset, bytes)| (*offset, bytes.len() as u32));
        let append = match suffix {
            Some((offset, len)) => format!(
                r#"(if (call $ends_with (local.get $n) (i32.const {offset}) (i32.const {len}))
      (then (return (i32.const 0))))
    (memory.copy (i32.const {OUTPUT}) (i32.const {SHARED}) (local.get $n))
    (memory.copy (i32.add (i32.const {OUTPUT}) (local.get $n)) (i32.const {offset}) (i32.const {len}))
    (global.set $out_len (i32.add (local.get $n) (i32.const {len})))
    (i32.const 1))"#
            ),
            None => format!(
                r#"(if (i32.eq (i32.load8_u (i32.add (i32.const {SHARED}) (i32.sub (local.get $n) (i32.const 1)))) (i32.const 10))
      (then (return (i32.const 0))))
    (memory.copy (i32.const {OUTPUT}) (i32.const {SHARED}) (local.get $n))
    (i32.store8 (i32.add (i32.const {OUTPUT}) (local.get $n)) (i32.const 10))
    (global.set $out_len (i32.add (local.get $n) (i32.const 1)))
    (i32.const 1))"#
            ),
        };
        let range = if self.range {
            format!(
                r#"  (func (export "format_range") (param i32 i32 i32) (result i32)
    (if (i32.eq (i32.load8_u (i32.const {SHARED})) (i32.const 63))
      (then (return (call $format (local.get 0)))))
    (i32.const 2))"#
            )
        } else {
            String::new()
        };
        let config_issues = if layout.iter().any(|(name, ..)| *name == "config_issues") {
            r#"  (func (export "get_config_issues") (param i32) (result i32) (call $static_config_issues))"#
        } else {
            ""
        };

        format!(
            r#"(module
  (import "env" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") {initial_pages})
  (global $len (mut i32) (i32.const 0))
  (global $out_len (mut i32) (i32.const 0))
  (global $broken (mut i32) (i32.const 0))
  (global $path_len (mut i32) (i32.const 0))
  (global $override_len (mut i32) (i32.const 0))
  (global $config_len (mut i32) (i32.const 0))
{data}
  (func $copy (param $src i32) (param $n i32) (result i32)
    (memory.copy (i32.const {SHARED}) (local.get $src) (local.get $n))
    (global.set $len (local.get $n))
    (local.get $n))
{getters}
  ;; Whether the first $n bytes of the shared buffer end with the $m bytes
  ;; at $src.
  (func $ends_with (param $n i32) (param $src i32) (param $m i32) (result i32)
    (local $i i32)
    (if (i32.lt_u (local.get $n) (local.get $m)) (then (return (i32.const 0))))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $m)))
        (if (i32.ne
              (i32.load8_u (i32.add (i32.add (i32.const {SHARED}) (i32.sub (local.get $n) (local.get $m))) (local.get $i)))
              (i32.load8_u (i32.add (local.get $src) (local.get $i))))
          (then (return (i32.const 0))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (i32.const 1))
  ;; Copies the shared buffer to $dst and returns its length.
  (func $record (param $dst i32) (result i32)
    (memory.copy (local.get $dst) (i32.const {SHARED}) (global.get $len))
    (global.get $len))
  ;; Copies the $n bytes at $src to the output at $at, followed by a newline
  ;; unless $last, and returns where the output ends.
  (func $emit (param $at i32) (param $src i32) (param $n i32) (param $last i32) (result i32)
    (memory.copy (i32.add (i32.const {OUTPUT}) (local.get $at)) (local.get $src) (local.get $n))
    (local.set $at (i32.add (local.get $at) (local.get $n)))
    (if (local.get $last) (then (return (local.get $at))))
    (i32.store8 (i32.add (i32.const {OUTPUT}) (local.get $at)) (i32.const 10))
    (i32.add (local.get $at) (i32.const 1)))
  (func $echo (param $override_len i32) (result i32)
    (local $at i32)
    (local.set $at (call $emit (i32.const 0) (i32.const {PATH}) (global.get $path_len) (i32.const 0)))
    (local.set $at (call $emit (local.get $at) (i32.const {OVERRIDE}) (local.get $override_len) (i32.const 0)))
    (global.set $out_len (call $emit (local.get $at) (i32.const {CONFIG}) (global.get $config_len) (i32.const 1)))
    (i32.const 1))
  (func $recurse (param i32) (result i32)
    (i32.add (call $recurse (i32.add (local.get 0) (i32.const 1))) (i32.const 1)))

  (func (export "dprint_plugin_version_4") (result i32) (i32.const 4))
  (func (export "get_shared_bytes_ptr") (result i32) (i32.const {SHARED}))
  (func (export "clear_shared_bytes") (param i32) (result i32)
    (global.set $len (local.get 0))
    (i32.const {SHARED}))
  (func (export "register_config") (param i32)
    (global.set $config_len (call $record (i32.const {CONFIG}))))
  (func (export "release_config") (param i32))
  (func (export "get_config_diagnostics") (param i32) (result i32) (call $static_diagnostics))
  (func (export "get_config_file_matching") (param i32) (result i32) (call $static_matching))
  (func (export "get_resolved_config") (param i32) (result i32) (call $static_resolved))
  (func (export "get_license_text") (result i32) (call $static_license))
  (func (export "get_plugin_info") (result i32) (call $static_info))
  (func (export "set_file_path")
    (global.set $path_len (call $record (i32.const {PATH}))))
  (func (export "set_override_config")
    (global.set $override_len (call $record (i32.const {OVERRIDE}))))
  (func (export "get_error_text") (result i32) (call $static_error))
  (func (export "get_formatted_text") (result i32)
    (call $copy (i32.const {OUTPUT}) (global.get $out_len)))
  (func $format (export "format") (param i32) (result i32)
    (local $first i32)
    (local $n i32)
    (local $override_len i32)
    (if (global.get $broken) (then unreachable))
    ;; As in dprint, an override configuration applies to one call.
    (local.set $override_len (global.get $override_len))
    (global.set $override_len (i32.const 0))
    (local.set $n (global.get $len))
    (if (i32.eqz (local.get $n)) (then (return (i32.const 0))))
    (local.set $first (i32.load8_u (i32.const {SHARED})))
    (if (i32.eq (local.get $first) (i32.const 63))
      (then (return (call $echo (local.get $override_len)))))
    (if (i32.eq (local.get $first) (i32.const 101)) (then (return (i32.const 2))))
    (if (i32.eq (local.get $first) (i32.const 116)) (then unreachable))
    (if (i32.eq (local.get $first) (i32.const 108)) (then (loop $forever (br $forever))))
    (if (i32.eq (local.get $first) (i32.const 109))
      (then (if (i32.eq (memory.grow (i32.const 2000)) (i32.const -1)) (then unreachable))))
    (if (i32.eq (local.get $first) (i32.const 115))
      (then (drop (call $recurse (i32.const 0)))))
    (if (i32.eq (local.get $first) (i32.const 112)) (then (global.set $broken (i32.const 1))))
    (if (i32.eq (local.get $first) (i32.const 119))
      (then
        (i32.store (i32.const {OUTPUT}) (i32.const {SHARED}))
        (i32.store (i32.const {OUTPUT_LEN}) (local.get $n))
        (drop (call $fd_write (i32.const 2) (i32.const {OUTPUT}) (i32.const 1) (i32.const {OUTPUT_WRITTEN})))
        unreachable))
    (if (i32.eq (local.get $first) (i32.const 120))
      (then
        (drop (call $fd_write (i32.const 2) (i32.const {OUTPUT}) (i32.const 100000000) (i32.const {OUTPUT_WRITTEN})))))
    (if (i32.eq (local.get $first) (i32.const 121))
      (then
        (i32.store (i32.const {OUTPUT}) (i32.const {SHARED}))
        (i32.store (i32.const {OUTPUT_LEN}) (i32.const -1))
        (drop (call $fd_write (i32.const 2) (i32.const {OUTPUT}) (i32.const 1) (i32.const {OUTPUT_WRITTEN})))))
    {append}
{lint}{fixes}{config_issues}{range})
"#
        )
    }

    /// Returns the compiled module.
    pub fn bytes(&self) -> Vec<u8> {
        wat::parse_str(self.wat()).expect("the test guest is valid WAT")
    }
}
