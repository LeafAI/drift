use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use thiserror::Error;

use crate::environment::Environment;
use crate::hir::{ImportSpec, Stmt};
use crate::interpreter::Interpreter;
use crate::parser::ScriptParser;
use crate::value::DriftValue;

#[derive(Error, Debug)]
pub enum ModuleError {
    #[error("circular dependency detected: {path} (chain: {chain})")]
    CircularDependency { path: String, chain: String },

    #[error("module file not found: {path}")]
    FileNotFound { path: String },

    #[error("failed to read module: {path}: {reason}")]
    IoError { path: String, reason: String },

    #[error("parse error in module {path}: {error}")]
    ParseError { path: String, error: String },

    #[error("runtime error in module {path}: {error}")]
    RuntimeError { path: String, error: String },

    #[error("import not found: '{name}' in module '{from}'")]
    ImportNotFound { name: String, from: String },

    #[error("invalid import source: {module_source}")]
    InvalidSource { module_source: String },
}

pub struct Module {
    pub path: PathBuf,
    pub exports: HashMap<String, DriftValue>,
    pub env: Arc<Environment>,
}

impl std::fmt::Debug for Module {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Module")
            .field("path", &self.path)
            .field("exports", &self.exports.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Module {
    pub fn get_export(&self, name: &str) -> Option<DriftValue> {
        self.exports.get(name).cloned()
    }
}

pub struct ModuleLoader {
    cache: HashMap<PathBuf, Arc<Module>>,
    loading: HashSet<PathBuf>,
    parser: ScriptParser,
}

impl ModuleLoader {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            loading: HashSet::new(),
            parser: ScriptParser::new(),
        }
    }

    pub fn load<'a>(
        &'a mut self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Arc<Module>, ModuleError>> + 'a>> {
        Box::pin(async move { self.load_inner(path).await })
    }

    async fn load_inner(&mut self, path: &Path) -> Result<Arc<Module>, ModuleError> {
        let canonical = path
            .canonicalize()
            .map_err(|_| ModuleError::FileNotFound {
                path: path.display().to_string(),
            })?;

        if let Some(cached) = self.cache.get(&canonical) {
            return Ok(Arc::clone(cached));
        }

        if self.loading.contains(&canonical) {
            let chain: Vec<String> = self
                .loading
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            return Err(ModuleError::CircularDependency {
                path: canonical.display().to_string(),
                chain: chain.join(" -> "),
            });
        }

        self.loading.insert(canonical.clone());

        let source = std::fs::read_to_string(&canonical).map_err(|e| ModuleError::IoError {
            path: canonical.display().to_string(),
            reason: e.to_string(),
        })?;

        let stmts = self
            .parser
            .parse(&source)
            .map_err(|e| ModuleError::ParseError {
                path: canonical.display().to_string(),
                error: e.to_string(),
            })?;

        let (import_stmts, reexport_stmts, body_stmts) = Self::partition_statements(&stmts);

        let env = Arc::new(Environment::new());
        let mut interp = Interpreter::with_env(env.clone());

        for import_stmt in &import_stmts {
            self.process_import(import_stmt, &canonical, &mut interp)
                .await?;
        }

        interp
            .evaluate(&body_stmts)
            .await
            .map_err(|e| ModuleError::RuntimeError {
                path: canonical.display().to_string(),
                error: e.to_string(),
            })?;

        let mut exports = interp.get_all_exported();

        for reexport_stmt in &reexport_stmts {
            self.process_reexport(reexport_stmt, &canonical, &mut exports)
                .await?;
        }

        self.loading.remove(&canonical);

        let module = Arc::new(Module {
            path: canonical.clone(),
            exports,
            env,
        });

        self.cache.insert(canonical, Arc::clone(&module));

        Ok(module)
    }

    fn partition_statements(
        stmts: &[Stmt],
    ) -> (Vec<Stmt>, Vec<Stmt>, Vec<Stmt>) {
        let mut import_stmts = Vec::new();
        let mut reexport_stmts = Vec::new();
        let mut body_stmts = Vec::new();

        for stmt in stmts {
            match stmt {
                Stmt::ImportDecl { .. } => {
                    import_stmts.push(stmt.clone());
                }
                Stmt::ReExportDecl { .. } => {
                    reexport_stmts.push(stmt.clone());
                }
                _ => {
                    body_stmts.push(stmt.clone());
                }
            }
        }

        (import_stmts, reexport_stmts, body_stmts)
    }

    pub fn resolve_module_path(source: &str, referrer: &Path) -> Result<PathBuf, ModuleError> {
        if !source.starts_with('.') {
            return Err(ModuleError::InvalidSource {
                module_source: source.to_string(),
            });
        }

        let referrer_dir = referrer
            .parent()
            .ok_or_else(|| ModuleError::InvalidSource {
                module_source: source.to_string(),
            })?;

        let resolved = referrer_dir.join(source);

        let with_ext = if resolved.extension().is_none() {
            let mut p = resolved.as_path().to_path_buf();
            p.set_extension("drift");
            p
        } else {
            resolved.clone()
        };

        if with_ext.exists() {
            return Ok(with_ext);
        }

        if resolved.exists() {
            return Ok(resolved);
        }

        Err(ModuleError::FileNotFound {
            path: with_ext.display().to_string(),
        })
    }

    fn process_import<'a>(
        &'a mut self,
        stmt: &'a Stmt,
        referrer: &'a Path,
        interp: &'a mut Interpreter,
    ) -> Pin<Box<dyn Future<Output = Result<(), ModuleError>> + 'a>> {
        Box::pin(async move {
            if let Stmt::ImportDecl {
                specifiers,
                source,
                ..
            } = stmt
            {
                let module_path = Self::resolve_module_path(source, referrer)?;
                let dep_module = self.load(&module_path).await?;

                for spec in specifiers {
                    match spec {
                        ImportSpec::Named { name, alias } => {
                            let value = dep_module.get_export(name).ok_or_else(|| {
                                ModuleError::ImportNotFound {
                                    name: name.clone(),
                                    from: source.clone(),
                                }
                            })?;
                            let local_name = alias.as_ref().unwrap_or(name);
                            interp.env().define_const(local_name.clone(), value);
                        }
                        ImportSpec::Default(name) => {
                            let value = dep_module.get_export("default").ok_or_else(|| {
                                ModuleError::ImportNotFound {
                                    name: "default".to_string(),
                                    from: source.clone(),
                                }
                            })?;
                            interp.env().define_const(name.clone(), value);
                        }
                        ImportSpec::Namespace(name) => {
                            let mut map = HashMap::new();
                            for (key, value) in &dep_module.exports {
                                map.insert(key.clone(), value.clone());
                            }
                            interp
                                .env()
                                .define_const(name.clone(), DriftValue::Object(map));
                        }
                    }
                }
            }
            Ok(())
        })
    }

    fn process_reexport<'a>(
        &'a mut self,
        stmt: &'a Stmt,
        referrer: &'a Path,
        exports: &'a mut HashMap<String, DriftValue>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ModuleError>> + 'a>> {
        Box::pin(async move {
            if let Stmt::ReExportDecl {
                specifiers,
                source,
                ..
            } = stmt
            {
                let module_path = Self::resolve_module_path(source, referrer)?;
                let dep_module = self.load(&module_path).await?;

                for spec in specifiers {
                    match spec {
                        ImportSpec::Named { name, alias } => {
                            let value = dep_module.get_export(name).ok_or_else(|| {
                                ModuleError::ImportNotFound {
                                    name: name.clone(),
                                    from: source.clone(),
                                }
                            })?;
                            let export_name = alias.as_ref().unwrap_or(name);
                            exports.insert(export_name.clone(), value);
                        }
                        ImportSpec::Default(name) => {
                            let value = dep_module.get_export("default").ok_or_else(|| {
                                ModuleError::ImportNotFound {
                                    name: "default".to_string(),
                                    from: source.clone(),
                                }
                            })?;
                            exports.insert(name.clone(), value);
                        }
                        ImportSpec::Namespace(name) => {
                            let mut map = HashMap::new();
                            for (key, value) in &dep_module.exports {
                                map.insert(key.clone(), value.clone());
                            }
                            exports.insert(name.clone(), DriftValue::Object(map));
                        }
                    }
                }
            }
            Ok(())
        })
    }

    pub fn is_cached(&self, path: &Path) -> bool {
        if let Ok(canonical) = path.canonicalize() {
            self.cache.contains_key(&canonical)
        } else {
            false
        }
    }

    pub fn cache_size(&self) -> usize {
        self.cache.len()
    }

    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }
}

impl Default for ModuleLoader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct TempModuleDir {
        dir: tempfile::TempDir,
    }

    impl TempModuleDir {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().expect("failed to create temp dir"),
            }
        }

        fn write_file(&self, name: &str, content: &str) -> PathBuf {
            let path = self.dir.path().join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("failed to create dir");
            }
            let mut file =
                std::fs::File::create(&path).expect("failed to create file");
            file.write_all(content.as_bytes())
                .expect("failed to write file");
            path
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }
    }

    #[tokio::test]
    async fn test_relative_path_resolution() {
        let tmp = TempModuleDir::new();
        tmp.write_file("lib.drift", "export const PI = 3.14;");
        tmp.write_file(
            "main.drift",
            "import { PI } from './lib.drift'; export const result = PI;",
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let module = loader.load(&main_path).await.expect("load failed");

        let result = module.get_export("result").expect("export not found");
        assert!(matches!(result, DriftValue::Number(n) if (n - 3.14).abs() < f64::EPSILON));

        let lib_path = tmp.path().join("lib.drift");
        let lib_canonical = lib_path.canonicalize().expect("canonicalize");
        let lib_module = loader.cache.get(&lib_canonical).expect("lib in cache");
        let pi = lib_module.get_export("PI").expect("PI not found in lib");
        assert!(matches!(pi, DriftValue::Number(n) if (n - 3.14).abs() < f64::EPSILON));
    }

    #[tokio::test]
    async fn test_module_caching() {
        let tmp = TempModuleDir::new();
        tmp.write_file("shared.drift", "export const value = 42;");
        tmp.write_file(
            "a.drift",
            "import { value } from './shared.drift'; export const a_val = value;",
        );
        tmp.write_file(
            "b.drift",
            "import { value } from './shared.drift'; export const b_val = value;",
        );
        tmp.write_file(
            "main.drift",
            r#"
import { a_val } from './a.drift';
import { b_val } from './b.drift';
export const total = a_val + b_val;
"#,
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let module = loader.load(&main_path).await.expect("load failed");

        let total = module.get_export("total").expect("total not found");
        assert!(matches!(total, DriftValue::Number(84.0)));

        let shared_path = tmp.path().join("shared.drift");
        let shared_canonical = shared_path.canonicalize().expect("canonicalize");
        assert!(loader.is_cached(&shared_canonical));
        assert_eq!(loader.cache_size(), 4);
    }

    #[tokio::test]
    async fn test_circular_dependency_detection() {
        let tmp = TempModuleDir::new();
        tmp.write_file(
            "a.drift",
            "import { b } from './b.drift'; export const a = 1;",
        );
        tmp.write_file(
            "b.drift",
            "import { a } from './a.drift'; export const b = 2;",
        );

        let a_path = tmp.path().join("a.drift");
        let mut loader = ModuleLoader::new();
        let result = loader.load(&a_path).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            ModuleError::CircularDependency { path, chain } => {
                assert!(path.contains("a.drift") || path.contains("b.drift"));
                assert!(!chain.is_empty());
            }
            other => panic!("expected CircularDependency, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_reexport_chain() {
        let tmp = TempModuleDir::new();
        tmp.write_file("base.drift", "export const BASE_VALUE = 100;");
        tmp.write_file(
            "middle.drift",
            r#"export { BASE_VALUE } from './base.drift'; export const MIDDLE_VALUE = 200;"#,
        );
        tmp.write_file(
            "top.drift",
            r#"import { BASE_VALUE, MIDDLE_VALUE } from './middle.drift'; export const sum = BASE_VALUE + MIDDLE_VALUE;"#,
        );

        let top_path = tmp.path().join("top.drift");
        let mut loader = ModuleLoader::new();
        let module = loader.load(&top_path).await.expect("load failed");

        let sum = module.get_export("sum").expect("sum not found");
        assert!(matches!(sum, DriftValue::Number(300.0)));
    }

    #[tokio::test]
    async fn test_import_not_found_error() {
        let tmp = TempModuleDir::new();
        tmp.write_file("lib.drift", "export const foo = 1;");
        tmp.write_file(
            "main.drift",
            "import { nonexistent } from './lib.drift';",
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let result = loader.load(&main_path).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            ModuleError::ImportNotFound { name, from } => {
                assert_eq!(name, "nonexistent");
                assert_eq!(from, "./lib.drift");
            }
            other => panic!("expected ImportNotFound, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_namespace_import() {
        let tmp = TempModuleDir::new();
        tmp.write_file(
            "math.drift",
            "export const add = 1; export const sub = 2;",
        );
        tmp.write_file(
            "main.drift",
            "import * as Math from './math.drift'; export const result = Math;",
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let module = loader.load(&main_path).await.expect("load failed");

        let result = module.get_export("result").expect("result not found");
        if let DriftValue::Object(map) = result {
            assert!(map.contains_key("add"));
            assert!(map.contains_key("sub"));
        } else {
            panic!("expected object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_export_function() {
        let tmp = TempModuleDir::new();
        tmp.write_file(
            "lib.drift",
            "export function greet(name) { return 'Hello ' + name; }",
        );
        tmp.write_file(
            "main.drift",
            r#"import { greet } from './lib.drift'; export const msg = greet('World');"#,
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let module = loader.load(&main_path).await.expect("load failed");

        let msg = module.get_export("msg").expect("msg not found");
        if let DriftValue::String(s) = msg {
            assert_eq!(*s, "Hello World");
        } else {
            panic!("expected string, got {:?}", msg);
        }
    }

    #[tokio::test]
    async fn test_non_relative_import_error() {
        let tmp = TempModuleDir::new();
        tmp.write_file(
            "main.drift",
            "import { foo } from 'some-package';",
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let result = loader.load(&main_path).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            ModuleError::InvalidSource { module_source } => {
                assert_eq!(module_source, "some-package");
            }
            other => panic!("expected InvalidSource, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_import_alias() {
        let tmp = TempModuleDir::new();
        tmp.write_file("lib.drift", "export const myValue = 99;");
        tmp.write_file(
            "main.drift",
            "import { myValue as val } from './lib.drift'; export const result = val;",
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let module = loader.load(&main_path).await.expect("load failed");

        let result = module.get_export("result").expect("result not found");
        assert!(matches!(result, DriftValue::Number(99.0)));
    }

    #[tokio::test]
    async fn test_reexport_with_alias() {
        let tmp = TempModuleDir::new();
        tmp.write_file("base.drift", "export const internalValue = 42;");
        tmp.write_file(
            "facade.drift",
            r#"export { internalValue as publicValue } from './base.drift';"#,
        );
        tmp.write_file(
            "main.drift",
            "import { publicValue } from './facade.drift'; export const result = publicValue;",
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let module = loader.load(&main_path).await.expect("load failed");

        let result = module.get_export("result").expect("result not found");
        assert!(matches!(result, DriftValue::Number(42.0)));
    }

    #[tokio::test]
    async fn test_file_not_found_error() {
        let tmp = TempModuleDir::new();
        tmp.write_file(
            "main.drift",
            "import { foo } from './nonexistent.drift';",
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let result = loader.load(&main_path).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            ModuleError::FileNotFound { path } => {
                assert!(path.contains("nonexistent.drift"));
            }
            other => panic!("expected FileNotFound, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_nested_directory_import() {
        let tmp = TempModuleDir::new();
        tmp.write_file(
            "utils/math.drift",
            "export const square = function(x) { return x * x; };",
        );
        tmp.write_file(
            "main.drift",
            r#"import { square } from './utils/math.drift'; export const result = square(5);"#,
        );

        let main_path = tmp.path().join("main.drift");
        let mut loader = ModuleLoader::new();
        let module = loader.load(&main_path).await.expect("load failed");

        let result = module.get_export("result").expect("result not found");
        assert!(matches!(result, DriftValue::Number(25.0)));
    }

    #[tokio::test]
    async fn test_duplicate_load_returns_cached() {
        let tmp = TempModuleDir::new();
        tmp.write_file("lib.drift", "export const x = 1;");

        let lib_path = tmp.path().join("lib.drift");
        let mut loader = ModuleLoader::new();

        let m1 = loader.load(&lib_path).await.expect("first load failed");
        let m2 = loader.load(&lib_path).await.expect("second load failed");

        assert_eq!(loader.cache_size(), 1);
        assert!(Arc::ptr_eq(&m1, &m2));
    }

    #[tokio::test]
    async fn test_clear_cache() {
        let tmp = TempModuleDir::new();
        tmp.write_file("lib.drift", "export const x = 1;");

        let lib_path = tmp.path().join("lib.drift");
        let mut loader = ModuleLoader::new();
        loader.load(&lib_path).await.expect("load failed");
        assert_eq!(loader.cache_size(), 1);

        loader.clear_cache();
        assert_eq!(loader.cache_size(), 0);

        loader.load(&lib_path).await.expect("reload failed");
        assert_eq!(loader.cache_size(), 1);
    }
}
