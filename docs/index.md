---
layout: home
title: Dev tools, env vars, and tasks in one CLI
description: Install a project's tools, set its environment variables, and run its tasks from one mise.toml that works in your shell, editor, and CI.
socialDescription: Install tools, set environment variables, and run tasks from one mise.toml.

# The custom HomeHero renders the hero. These values supply the llms.txt header.
hero:
  name: mise-en-place
  tagline: Dev tools, env vars, and tasks in one CLI
---

<script setup>
import ProjectSwitchDiagram from "./.vitepress/theme/ProjectSwitchDiagram.vue";
</script>

<section class="landing-page" aria-label="mise overview">
  <div class="landing-row">
    <div>
      <p class="landing-kicker">GitHub · Experimental</p>
      <h2>Let mise open your update PRs</h2>
      <p>Keep tools, packages, GitHub Actions and Docker images current. Set the policy in <code>mise.toml</code>, preview the groups locally and let a scheduled workflow open pull requests for review.</p>
      <a class="landing-link" href="/dev-tools/upgrade-prs.html">Preview your first update →</a>
    </div>
    <section class="landing-update" aria-label="Example pull request">
      <div class="update-branch">
        <svg aria-hidden="true" width="20" height="20" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">
          <circle cx="4" cy="4" r="2"/><circle cx="4" cy="16" r="2"/><circle cx="16" cy="16" r="2"/>
          <path d="M4 6v8m12 0V7a3 3 0 0 0-3-3H9m3-3L9 4l3 3"/>
        </svg>
        mise/upgrade-tools
      </div>
      <h3>Upgrade 2 tools</h3>
      <dl>
        <div><dt>node</dt><dd>24.10.0 <span>→</span> <strong>24.11.0</strong></dd></div>
        <div><dt>ruff</dt><dd>0.14.0 <span>→</span> <strong>0.14.2</strong></dd></div>
      </dl>
      <a class="landing-link" href="/dev-tools/update-migration.html">Switch from Renovate →</a>
    </section>
  </div>

  <div class="landing-row">
    <div>
      <p class="landing-kicker">Tool registry</p>
      <h2>Choose from 1,000+ tools</h2>
      <p>Start with <code>mise use node@24</code>. Add Python, Terraform, or any other tool your project needs. You can also install directly from <a href="/dev-tools/backends/github.html">GitHub releases</a>, <a href="/dev-tools/backends/npm.html">npm</a>, <a href="/dev-tools/backends/cargo.html">Cargo</a>, and <a href="/dev-tools/backends/">other sources</a>.</p>
      <a class="landing-link" href="/registry.html">Browse the registry →</a>
    </div>
    <section class="landing-nix" aria-labelledby="nix-heading">
      <p class="landing-kicker">Experimental · Powered by <a href="https://github.com/jdx/jdix">jdix</a></p>
      <h3 id="nix-heading">Use nixpkgs without installing Nix</h3>
      <p>Try <code>jq</code> on Linux x64 or Apple Silicon. mise keeps packages in your home directory, with no daemon or root access required.</p>
      <code class="nix-command">MISE_EXPERIMENTAL=1 mise exec nix:jq -- jq --version</code>
      <a class="landing-link" href="/dev-tools/backends/nix.html">Explore nixpkgs and flakes →</a>
    </section>
  </div>

  <div class="landing-row">
    <div>
      <p class="landing-kicker">Shell activation</p>
      <h2>Switch projects with <code>cd</code></h2>
      <p>One app needs Node 22. The next needs Node 24. Once you <a href="/shell-setup.html">activate mise</a> and install both versions, your shell picks the right one as you change directories. Your environment variables change with it.</p>
      <p>Already have a <code>.nvmrc</code> or <code>.python-version</code>? You can <a href="/dev-tools/versions.html#idiomatic-version-files">keep using it</a>.</p>
      <a class="landing-link" href="/concepts/explore.html">See how mise picks a version →</a>
    </div>
    <ProjectSwitchDiagram />
  </div>

  <div class="landing-row">
    <div>
      <p class="landing-kicker">From laptop to CI</p>
      <h2>Share your setup</h2>
      <p>Commit <code>mise.toml</code> so teammates can install the tools and run the tests in a fresh checkout. Add a <a href="/dev-tools/mise-lock.html">lockfile</a> to pin exact versions and <a href="/security/verification.html#download-verification">verify downloads</a> across platforms.</p>
      <a class="landing-link" href="/learn/run.html">Build your first project →</a>
    </div>
    <nav class="landing-paths" aria-label="More guides">
      <a href="/learn/join.html">Join an existing project</a>
      <a href="/learn/migrate.html">Switch from another tool</a>
      <a href="/ide-integration.html">Connect your editor</a>
      <a href="/continuous-integration.html">Run tasks in CI</a>
      <a href="/dotfiles.html">Manage your dotfiles</a>
      <a href="/mise-cookbook/">Find a recipe in the cookbook</a>
    </nav>
  </div>

  <div class="landing-end">
    <p>Open source · MIT licensed · <a href="https://github.com/jdx/mise">GitHub</a></p>
    <a href="/demo.html">Read the terminal demo transcript →</a>
    <a href="https://mr-boxington.jdx.dev/">Share Cargo builds with Mr Boxington ↗</a>
  </div>
</section>
