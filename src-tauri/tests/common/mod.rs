//! Shared helpers for tests that run real conversion engines.
use file2file_lib::converter::{convert_single_file, ConversionRequest, ConversionResult};
use file2file_lib::sidecar::get_binary_command;
use std::path::{Path, PathBuf};
use tauri::test::MockRuntime;

pub struct Lab {
    app: tauri::App<MockRuntime>,
    dir: tempfile::TempDir,
}

impl Lab {
    pub fn new() -> Self {
        Self {
            app: tauri::test::mock_builder()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap(),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    #[allow(dead_code)] // Each test binary uses a different part of this module.
    pub fn app(&self) -> &tauri::AppHandle<MockRuntime> {
        self.app.handle()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Run an engine inside the test directory and return what it printed.
    pub async fn engine(&self, name: &str, args: &[&str]) -> String {
        let output = get_binary_command(self.app.handle(), name)
            .await
            .unwrap()
            .args(args)
            .current_dir(self.dir.path())
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{name} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    pub async fn convert(
        &self,
        input: &str,
        target: &str,
        configure: impl FnOnce(&mut ConversionRequest),
    ) -> ConversionResult {
        let mut request = ConversionRequest::new(self.path(input).to_str().unwrap(), target);
        configure(&mut request);
        convert_single_file(self.app.handle().clone(), request)
            .await
            .unwrap()
    }

    /// Convert and return the output path, failing the test on any error.
    pub async fn converted(
        &self,
        input: &str,
        target: &str,
        configure: impl FnOnce(&mut ConversionRequest),
    ) -> String {
        let result = self.convert(input, target, configure).await;
        assert!(result.success, "{input} to {target}: {:?}", result.error);
        let output = Path::new(&result.output_path);
        assert!(
            output.metadata().unwrap().len() > 0,
            "{input} to {target} is empty"
        );
        result.output_path
    }
}
