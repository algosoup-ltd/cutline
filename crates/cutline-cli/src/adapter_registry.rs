use cutline_adapter_generic::GenericFallbackAdapter;
use cutline_adapter_rust::RustAdapter;
use cutline_adapter_ts::TypeScriptAdapter;
use cutline_core::adapter_contract::LanguageAdapter;

/// Holds all built-in language adapters registered into the Cutline CLI.
pub struct AdapterRegistry {
    rust: RustAdapter,
    ts: TypeScriptAdapter,
    generic: GenericFallbackAdapter,
}

impl AdapterRegistry {
    pub fn default_builtin() -> Self {
        Self {
            rust: RustAdapter,
            ts: TypeScriptAdapter,
            generic: GenericFallbackAdapter,
        }
    }

    pub fn as_slice(&self) -> Vec<&dyn LanguageAdapter> {
        vec![&self.rust, &self.ts, &self.generic]
    }
}
