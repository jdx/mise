use super::*;

impl Vfox {
    pub async fn backend_list_versions(
        &self,
        sdk: &str,
        tool: &str,
        options: IndexMap<String, toml::Value>,
    ) -> Result<Vec<BackendVersion>> {
        self.backend_list_versions_and_aliases(sdk, tool, options)
            .await
            .map(|r| r.versions)
    }

    /// Like [`Self::backend_list_versions`], with the version aliases the
    /// plugin reports.
    pub async fn backend_list_versions_and_aliases(
        &self,
        sdk: &str,
        tool: &str,
        options: IndexMap<String, toml::Value>,
    ) -> Result<BackendListVersionsResponse> {
        let plugin = self.get_sdk_detached(sdk)?;
        let ctx = BackendListVersionsContext {
            tool: tool.to_string(),
            options,
        };
        plugin.backend_list_versions(ctx).await
    }

    pub async fn backend_search_tools(
        &self,
        sdk: &str,
        query: String,
    ) -> Result<Option<Vec<BackendTool>>> {
        let plugin = self.get_sdk_detached(sdk)?;
        if !plugin
            .get_metadata()?
            .hooks
            .contains("backend_search_tools")
        {
            return Ok(None);
        }
        let ctx = BackendSearchToolsContext { query };
        plugin
            .backend_search_tools(ctx)
            .await
            .map(|r| Some(r.tools))
    }

    pub async fn backend_list_tools(&self, sdk: &str) -> Result<Option<Vec<BackendTool>>> {
        let plugin = self.get_sdk_detached(sdk)?;
        if !plugin.get_metadata()?.hooks.contains("backend_list_tools") {
            return Ok(None);
        }
        plugin
            .backend_list_tools(BackendListToolsContext {})
            .await
            .map(|r| Some(r.tools))
    }

    pub async fn backend_install(
        &self,
        sdk: &str,
        tool: &str,
        version: &str,
        install_path: PathBuf,
        download_path: PathBuf,
        options: IndexMap<String, toml::Value>,
    ) -> Result<()> {
        let plugin = self.get_sdk_detached(sdk)?;
        // The hook's commands do not run in mise's working directory.
        let ctx = BackendInstallContext {
            tool: tool.to_string(),
            version: version.to_string(),
            install_path: std::path::absolute(install_path)?,
            download_path: std::path::absolute(download_path)?,
            options,
        };
        plugin.backend_install(ctx).await?;
        Ok(())
    }

    /// Runs the plugin's `BackendUninstall` hook, if it has one, before mise removes the
    /// install directory.
    pub async fn backend_uninstall(
        &self,
        sdk: &str,
        tool: &str,
        version: &str,
        install_path: PathBuf,
        download_path: PathBuf,
        options: IndexMap<String, toml::Value>,
    ) -> Result<()> {
        let plugin = self.get_sdk_detached(sdk)?;
        if !plugin.get_metadata()?.hooks.contains("backend_uninstall") {
            return Ok(());
        }
        // The hook's commands do not run in mise's working directory.
        plugin
            .backend_uninstall(BackendUninstallContext {
                tool: tool.to_string(),
                version: version.to_string(),
                install_path: std::path::absolute(install_path)?,
                download_path: std::path::absolute(download_path)?,
                options,
            })
            .await
    }

    pub async fn backend_exec_env(
        &self,
        sdk: &str,
        tool: &str,
        version: &str,
        install_path: PathBuf,
        options: IndexMap<String, toml::Value>,
    ) -> Result<Vec<EnvKey>> {
        let plugin = self.get_sdk_with_env(sdk)?;
        // Outside a trusted directory the hook's commands do not run in mise's
        // working directory.
        let ctx = BackendExecEnvContext {
            tool: tool.to_string(),
            version: version.to_string(),
            install_path: std::path::absolute(install_path)?,
            options,
        };
        let response = plugin.backend_exec_env(ctx).await?;
        if let Some(recorder) = &self.hook_dependencies {
            let mut deps = recorder.lock().unwrap();
            if response.cacheable == Some(false) {
                deps.cacheable = false;
            }
            deps.watch(response.watch_files);
        }
        Ok(response.env_vars)
    }

    pub async fn package_installed(
        &self,
        sdk: &str,
        ctx: PackageInstalledContext,
    ) -> Result<PackageInstalledResponse> {
        self.get_sdk_with_env(sdk)?.package_installed(ctx).await
    }

    pub async fn package_install(
        &self,
        sdk: &str,
        ctx: PackageActionContext,
    ) -> Result<PackageActionResponse> {
        self.get_sdk_with_env(sdk)?.package_install(ctx).await
    }

    pub async fn package_upgrade(
        &self,
        sdk: &str,
        ctx: PackageActionContext,
    ) -> Result<PackageActionResponse> {
        self.get_sdk_with_env(sdk)?.package_upgrade(ctx).await
    }

    pub async fn package_uninstall(
        &self,
        sdk: &str,
        ctx: PackageUninstallContext,
    ) -> Result<PackageActionResponse> {
        self.get_sdk_with_env(sdk)?.package_uninstall(ctx).await
    }

    pub async fn package_outdated(
        &self,
        sdk: &str,
        ctx: PackageOutdatedContext,
    ) -> Result<PackageOutdatedResponse> {
        self.get_sdk_with_env(sdk)?.package_outdated(ctx).await
    }

    pub async fn settings_read(
        &self,
        sdk: &str,
        ctx: SettingsReadContext,
    ) -> Result<SettingsReadResponse> {
        self.get_sdk_with_env(sdk)?.settings_read(ctx).await
    }

    pub async fn settings_write(
        &self,
        sdk: &str,
        ctx: SettingsWriteContext,
    ) -> Result<SettingsWriteResponse> {
        self.get_sdk_with_env(sdk)?.settings_write(ctx).await
    }

    pub async fn service_status(
        &self,
        sdk: &str,
        ctx: ServiceStatusContext,
    ) -> Result<ServiceStatusResponse> {
        self.get_sdk_with_env(sdk)?.service_status(ctx).await
    }

    pub async fn service_start(&self, sdk: &str, ctx: ServiceActionContext) -> Result<()> {
        self.get_sdk_with_env(sdk)?.service_start(ctx).await
    }

    pub async fn service_stop(&self, sdk: &str, ctx: ServiceActionContext) -> Result<()> {
        self.get_sdk_with_env(sdk)?.service_stop(ctx).await
    }
}
