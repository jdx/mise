---
description: "Run Terraform or OpenTofu commands for a subdirectory as mise tasks: init, check, plan and apply."
---

# Terraform and OpenTofu

Pin Terraform or OpenTofu for a project, run init, validate, plan, and apply
from a `terraform/` subdirectory without repeating `-chdir`, cache `init`
between runs, apply saved plan files safely, and switch environments with
`MISE_ENV`.

The recipe assumes a `terraform/` directory that holds your `.tf` files and
`.terraform.lock.hcl`, with provider credentials available in your environment.

## Run Terraform from a subdirectory {#managing-terraform-opentofu-projects}

A [task template](/tasks/templates.html) sets `dir = "terraform"` once for all
Terraform tasks while keeping other project tasks at the repository root. If the
repository contains only Terraform tasks, you can set `dir = "terraform"` under
[`[task_config]`](/tasks/task-configuration.html#task_config.dir) instead.

```toml [mise.toml]
[tools]
terraform = "1"

[task_templates.terraform]
dir = "terraform"

[tasks."terraform:init"]
extends = "terraform"
description = "Initialize providers and backend"
sources = ["**/*.tf", ".terraform.lock.hcl"]
outputs = [".terraform"]
run = "terraform init"

[tasks."terraform:format"]
extends = "terraform"
description = "Format Terraform files"
run = "terraform fmt -recursive"

[tasks."terraform:format-check"]
extends = "terraform"
description = "Check formatting without modifying files"
run = "terraform fmt -check -recursive"

[tasks."terraform:validate"]
extends = "terraform"
description = "Validate the configuration"
depends = ["terraform:init"]
run = "terraform validate"

[tasks."terraform:check"]
description = "Check formatting and validate the configuration"
depends = ["terraform:format-check", "terraform:validate"]

[tasks."terraform:plan"]
extends = "terraform"
description = "Create an execution plan for the active workspace"
depends = ["terraform:init"]
run = '''terraform plan -out="tfplan-{{ env.TF_WORKSPACE | default(value='default') }}"'''

[tasks."terraform:apply"]
extends = "terraform"
description = "Apply the saved execution plan"
confirm = { message = "Apply the saved Terraform plan?", default = "no" }
run = [
  '''terraform apply "tfplan-{{ env.TF_WORKSPACE | default(value='default') }}"''',
  '''rm -f "tfplan-{{ env.TF_WORKSPACE | default(value='default') }}"''',
]
run_windows = [
  '''terraform apply "tfplan-{{ env.TF_WORKSPACE | default(value='default') }}"''',
  '''del /f /q "tfplan-{{ env.TF_WORKSPACE | default(value='default') }}"''',
]

[tasks."terraform:destroy"]
extends = "terraform"
description = "Destroy the managed infrastructure"
depends = ["terraform:init"]
interactive = true
run = "terraform destroy"
```

Because `sources` and `outputs` resolve relative to each task's `dir`,
`terraform:init` checks `terraform/**/*.tf` and `terraform/.terraform.lock.hcl`
against `terraform/.terraform` and skips re-running `terraform init` when
nothing changed. Pass `mise run --force terraform:init` after upgrading
providers, after changing backend configuration outside `.tf` files, or if a
previous `terraform:init` failed partway through and left a partial
`.terraform` directory. For CI jobs that run `terraform validate` without
backend credentials, run `terraform init -backend=false` in a dedicated CI task.

Run a check, generate and inspect a plan, then apply that exact plan:

```sh
mise run terraform:check
mise run terraform:plan
mise run terraform:apply
```

`terraform:plan` writes `terraform/tfplan-<workspace>` based on `TF_WORKSPACE`
(defaulting to `terraform/tfplan-default` when `TF_WORKSPACE` is unset), keeping
staging and production plans separate. Select workspaces with `TF_WORKSPACE` or
`mise -E <env>` rather than `terraform workspace select` so the plan filename
always matches the active workspace. `terraform:apply` prompts with
[`confirm`](/tasks/task-configuration.html#confirm) (defaulting to `no`),
applies that workspace's saved plan so nothing drifts between review and apply,
and removes the plan file once applied. `terraform:destroy` sets
[`interactive = true`](/tasks/task-configuration.html#interactive) so Terraform's
own confirmation prompt gets the terminal.

Add `terraform/.terraform/` and `terraform/tfplan-*` to `.gitignore`, because a
saved plan file can contain sensitive values.

## Use OpenTofu {#use-opentofu}

Replace `terraform = "1"` with `opentofu = "1"` and replace the `terraform`
command with `tofu` in each task. The `terraform/` directory and task names can
stay, or you can rename them to match your repository.

## Read the version from `.terraform-version` {#read-the-version-from-terraform-version}

If the project already has a `.terraform-version` (tfenv) or
`.opentofu-version` (tofuenv) file, enable it as an
[idiomatic version file](/dev-tools/versions.html#idiomatic-version-files)
instead of setting the version under `[tools]`:

```toml [mise.toml]
[settings]
idiomatic_version_file_enable_tools = ["terraform"]
```

Use `"opentofu"` for `.opentofu-version`.

## Manage staging and production with `MISE_ENV` {#multi-environment-with-mise-env}

Use [config environments](/configuration/environments.html) to keep per-environment
Terraform variables and workspace names in separate files alongside `mise.toml`:

::: code-group

```toml [mise.staging.toml]
[env]
TF_WORKSPACE = "staging"
TF_VAR_environment = "staging"
```

```toml [mise.prod.toml]
[env]
TF_WORKSPACE = "prod"
TF_VAR_environment = "prod"
```

:::

Select an environment with `-E` or `MISE_ENV`:

```sh
mise -E staging run terraform:plan
mise -E staging run terraform:apply
mise -E prod run terraform:plan
```

Because `mise.toml` stays loaded underneath the environment file, the same
`terraform:*` tasks target whichever environment you select.

## Supply credentials and sensitive variables {#load-credentials-from-a-dotenv-file}

For local development with an untracked dotenv file, load it with
[`_.file`](/environments/#env-file) and enable `redact = true` so mise masks its
values in captured task output:

```toml [mise.toml]
[env]
_.file = { path = ".env", redact = true }
```

Keep plaintext `.env` and `*.tfvars` files out of version control. For shared
teams and CI, see [secrets](/environments/secrets/) to fetch credentials and
`TF_VAR_*` values from a secret manager with
[fnox](/environments/secrets/fnox.html) or decrypt committed files with
[SOPS](/environments/secrets/sops.html).
