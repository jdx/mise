# frozen_string_literal: true

# Extract Homebrew Cask metadata used by mise without loading Homebrew.

module JSON
  def self.generate(value)
    case value
    when Hash
      "{#{value.map { |key, item| "#{generate(key.to_s)}:#{generate(item)}" }.join(",")}}"
    when Array
      "[#{value.map { |item| generate(item) }.join(",")}]"
    when String
      '"' + value.each_codepoint.map { |codepoint|
        case codepoint
        when 0x08 then "\\b"
        when 0x09 then "\\t"
        when 0x0a then "\\n"
        when 0x0c then "\\f"
        when 0x0d then "\\r"
        when 0x22 then '\\"'
        when 0x5c then "\\\\"
        when 0...0x20 then format("\\u%04x", codepoint)
        else codepoint.chr("UTF-8")
        end
      }.join + '"'
    when Numeric then value.to_s
    when true then "true"
    when false then "false"
    when nil then "null"
    else raise TypeError, "cannot encode #{value.class} as JSON"
    end
  end
end

CASK_FILE = ENV.fetch("MISE_BREW_SOURCE_PATH")

# Preserve target interpolation for resolution against mise's configured prefix.
HOMEBREW_PREFIX = "$HOMEBREW_PREFIX".freeze

# Match Homebrew's serialized Pathname-like staged_path while keeping the value
# relocatable. Some casks use Pathname operations before declaring artifacts.
class StagedPath < String
  def /(other) = self.class.new(File.join(self, other.to_s))
  def dirname = self.class.new(File.dirname(self))
end

# Metadata extraction does not have an extracted archive to inspect. Homebrew's
# API generator likewise emits no artifacts for cask-source globs at this stage.
class Dir
  def self.[](*) = []
  def self.glob(*) = []
end

module OS
  def self.mac? = ENV.fetch("MISE_BREW_OS") == "macos"
  def self.linux? = ENV.fetch("MISE_BREW_OS") == "linux"
end

class MacOSVersion
  include Comparable

  SYMBOLS = {
    golden_gate: "27", tahoe: "26", sequoia: "15", sonoma: "14", ventura: "13",
    monterey: "12", big_sur: "11", catalina: "10.15", mojave: "10.14",
    high_sierra: "10.13", sierra: "10.12", el_capitan: "10.11"
  }.freeze

  def self.host
    @host ||= new(ENV.fetch("MISE_BREW_MACOS_VERSION"))
  end

  # What `MacOS.version` reports. Like Homebrew, it drops the patch release:
  # "15" for 15.3.1, "10.15" for 10.15.7.
  def self.release
    @release ||= begin
      parts = host.to_s.split(".")
      new(parts.first(parts.first.to_i >= 11 ? 1 : 2).join("."))
    end
  end

  def self.from_symbol(symbol) = new(SYMBOLS.fetch(symbol.to_sym))
  def initialize(version) = (@version = version.to_s)

  def <=>(other)
    other = self.class.from_symbol(other) if other.is_a?(Symbol)
    other = self.class.new(other.to_s) unless other.is_a?(MacOSVersion)
    # A missing component is zero: 15 == 15.0.
    size = [version_parts.size, other.version_parts.size].max
    mine, theirs = [version_parts, other.version_parts].map { |parts| parts + [0] * (size - parts.size) }
    mine <=> theirs
  end

  def version_parts = @version.split(".").map(&:to_i)

  def same_release?(other)
    other = self.class.from_symbol(other) if other.is_a?(Symbol)
    other = self.class.new(other.to_s) unless other.is_a?(MacOSVersion)
    mine = @version.split(".").map(&:to_i)
    theirs = other.to_s.split(".").map(&:to_i)
    mine[0] == theirs[0] && (mine[0] >= 11 || mine[1] == theirs[1])
  end

  def to_s = @version
  # `"15" == MacOS.version`, `case` and concatenation work, as in Homebrew.
  alias to_str to_s
end

# Casks branch on the release outside `on_*` blocks too:
# `if MacOS.version >= :tahoe`.
module MacOS
  def self.version = MacOSVersion.release
end

module Hardware
  module CPU
    def self.arm? = ENV.fetch("MISE_BREW_ARCH").match?(/arm|aarch64/)
    def self.intel? = !arm?
    def self.arch = arm? ? :arm64 : :x86_64
  end
end

class Array
  def second = self[1]
  def third = self[2]
  def fourth = self[3]
  def fifth = self[4]
end

# A String, like Homebrew's Cask::DSL::Version: casks call `sub` and other
# String methods on it, and block captures only work with the native methods.
class Version < String
  def initialize(value) = super(value.to_s)
  def csv = split(",").map { |part| self.class.new(part) }
  def before_comma = self.class.new(split(",", 2).first)
  def dots_to_underscores = tr(".", "_")
  def major = token(0)
  def minor = token(1)
  def patch = token(2)
  def major_minor = self.class.new(split(".")[0, 2].join("."))
  def major_minor_patch = self.class.new(split(".")[0, 3].join("."))

  private

  def token(index) = self.class.new(split(".")[index].to_s)
end

# Preserve Pathname-style composition for the install-time staged-path template.
# This intentionally omits parent traversal because the Rust flight-step format
# only supports commands rooted at the staged path itself.
class FlightStagedPath < String
  def /(other) = self.class.new(File.join(self, other.to_s))
end

# Collect declarative steps only; commands run later in the Rust installer.
class CaskFlightSteps
  attr_reader :steps

  def initialize(cask)
    @cask = cask
    @steps = []
    @guards = []
  end

  def version = @cask.version
  def arch = @cask.arch
  def appdir = @cask.appdir
  def staged_path = FlightStagedPath.new("{{staged_path}}")

  def run(command, base: nil, **options)
    path = { path: command.to_s }
    # Template roots become structured bases so the installer receives a
    # relative command path and resolves it in the correct flight context.
    if path[:path].start_with?("{{staged_path}}/")
      base = :staged_path if base.nil?
      path[:path] = path[:path].delete_prefix("{{staged_path}}/") if base == :staged_path
    elsif path[:path].start_with?("$APPDIR/")
      base = :appdir if base.nil?
      path[:path] = path[:path].delete_prefix("$APPDIR/") if base == :appdir
    elsif path[:path].start_with?("#{HOMEBREW_PREFIX}/")
      base = :homebrew_prefix if base.nil?
      path[:path] = path[:path].delete_prefix("#{HOMEBREW_PREFIX}/") if base == :homebrew_prefix
    end
    path[:base] = base.to_s unless base.nil?
    add_step(**options, type: "run", command: path)
  end

  def symlink(source, target, source_base: nil, target_base: nil, force: false, overwrite: false,
              uninstall: false, remove_on_uninstall: false, source_glob: false, sudo: false)
    add_step(type: "symlink",
             source: path_spec(source, source_base),
             target: path_spec(target, target_base),
             force: force || overwrite,
             uninstall: uninstall || remove_on_uninstall,
             source_glob: source_glob,
             sudo: sudo.is_a?(Symbol) ? sudo.to_s : sudo)
  end

  def if_path_exists(path, base: nil, &block)
    with_path_guard("if_exists", path, base, &block)
  end

  def unless_path_exists(path, base: nil, &block)
    with_path_guard("unless_exists", path, base, &block)
  end

  def on_macos(&block) = with_guard({ condition: "on", value: "macos" }, &block)
  def on_linux(&block) = with_guard({ condition: "on", value: "linux" }, &block)

  def method_missing(name, *, &block)
    raise "unsupported cask flight step DSL `#{name}`"
  end

  def respond_to_missing?(*) = true

  private

  def add_step(**step)
    step[:guards] = @guards + Array(step[:guards]) unless @guards.empty?
    @steps << step
  end

  # Homebrew resolves a relative path against the staged files unless it
  # says otherwise; absolute paths and roots such as `{{appdir}}`, `$APPDIR`,
  # `$HOMEBREW_PREFIX` and `$HOME` name their own.
  def path_spec(path, base)
    path = path.to_s
    # Source globs must name the staged files as their base.
    if path.start_with?("{{staged_path}}/")
      base = "staged_path"
      path = path.delete_prefix("{{staged_path}}/")
    end
    if path == "$HOME" || path.start_with?("$APPDIR", HOMEBREW_PREFIX, "$HOME/")
      base = nil
    else
      base ||= "staged_path" unless path.start_with?("/", "~", "{{")
    end
    base.nil? ? { path: path } : { base: base.to_s, path: path }
  end

  def with_path_guard(condition, path, base, &block)
    first = @steps.length
    with_guard(path_spec(path, base).merge(condition: condition), &block)
    # Homebrew checks a guard once for its whole block, but each step here
    # checks for itself, so an earlier step could change a later one's answer.
    raise "unsupported cask flight step: several steps under one path guard" if @steps.length > first + 1
  end

  def with_guard(guard)
    previous = @guards
    @guards = previous + [guard]
    yield
  ensure
    @guards = previous
  end
end

class CaskMetadata
  attr_reader :token, :artifacts, :formula_dependencies, :cask_dependencies,
              :conflicting_casks

  def initialize(token)
    @token = token
    @artifacts = []
    @formula_dependencies = []
    @cask_dependencies = []
    @conflicting_casks = []
    @arch_requirement = []
    @auto_updates = false
    @languages = {}
  end

  def version(value = nil)
    @version = Version.new(value) unless value.nil?
    @version
  end

  def arch(mapping = nil, **values)
    mapping = values if mapping.nil? && values.any?
    # As in Homebrew, nil (so "" in a URL) until a stanza names this CPU.
    return @arch if mapping.nil?
    @arch = Hardware::CPU.arm? ? mapping[:arm] || mapping["arm"] : mapping[:intel] || mapping["intel"]
  end

  def on_arch_conditional(values)
    Hardware::CPU.arm? ? values[:arm] || values["arm"] : values[:intel] || values["intel"]
  end

  def sha256(value = nil, **values)
    value = Hardware::CPU.arm? ? values[:arm] : values[:intel] if value.nil? && values.any?
    @sha256 = value.to_s unless value.nil?
  end

  def url(value = nil, **) = (@url = value.to_s unless value.nil?)
  def auto_updates(value = nil) = (@auto_updates = value unless value.nil?)

  # Metadata extraction never knows the real install location, so interpolate
  # the relocatable `$APPDIR` marker the Rust installer resolves against the
  # actual appdir (honoring `MISE_BREW_CASK_OPT_APPDIR`); the install-time shim
  # answers `appdir` with the real path directly.
  def appdir = "$APPDIR"

  # Homebrew serializes artifact and uninstall staged paths as a relocatable
  # Caskroom path. Flight steps use a different install-time template above.
  def staged_path
    StagedPath.new("#{HOMEBREW_PREFIX}/Caskroom/#{@token}/#{@version}")
  end

  def depends_on(values = nil, **kwargs)
    values = kwargs if values.nil?
    return unless values.is_a?(Hash)
    @formula_dependencies.concat(Array(values[:formula] || values["formula"]).map(&:to_s))
    @cask_dependencies.concat(Array(values[:cask] || values["cask"]).map(&:to_s))
    unless (macos = values[:macos] || values["macos"]).nil?
      requirement = macos_requirement(macos, ">=")
      # As in Homebrew, `:any` does not undo a release named before.
      @macos = requirement if @macos.nil? || !requirement.empty?
    end
    unless (maximum = values[:maximum_macos] || values["maximum_macos"]).nil?
      @maximum_macos = macos_requirement(maximum, "<=")
    end
    @arch_requirement.concat(Array(values[:arch] || values["arch"]).map { |arch| arch_requirement(arch) })
  end

  def conflicts_with(values = nil, **kwargs)
    values = kwargs if values.nil?
    return unless values.is_a?(Hash)
    @conflicting_casks.concat(Array(values[:cask] || values["cask"]).map(&:to_s))
  end

  def app(source, target: nil) = add_artifact("app", source, target)
  def suite(source, target: nil) = add_artifact("suite", source, target)
  def input_method(source, target: nil) = add_artifact("input_method", source, target)
  def binary(source, target: nil) = add_artifact("binary", source, target)
  # Keep pkg options such as `choices` so an install applies them instead of
  # silently installing every package component.
  def pkg(source, **options)
    value = [source.to_s]
    value << options.transform_keys(&:to_s) unless options.empty?
    @artifacts << { "pkg" => value }
  end
  def font(source, target: nil) = add_artifact("font", source, target)
  def manpage(source, target: nil) = add_artifact("manpage", source, target)
  def bash_completion(source, target: nil) = add_artifact("bash_completion", source, target)
  def zsh_completion(source, target: nil) = add_artifact("zsh_completion", source, target)
  def fish_completion(source, target: nil) = add_artifact("fish_completion", source, target)

  def generate_completions_from_executable(*commands, **options)
    value = commands.map(&:to_s)
    unless options.empty?
      value << options.each_with_object({}) do |(key, option), acc|
        # Casks pass options as symbols (`shells: [:bash]`);
        # stringify them here as the Rust side expects string.
        acc[key.to_s] = option.is_a?(Array) ? option.map(&:to_s) : option.to_s
      end
    end
    @artifacts << { "generate_completions_from_executable" => value }
  end

  # `command_wrapper "name", executable: "...", args: [...], env: {...}` or
  # `content: "..."`. The Rust side validates the options, so only stringify
  # them here, as for the other artifacts that take symbols.
  def command_wrapper(name, **options)
    value = options.each_with_object({}) do |(key, option), acc|
      acc[key.to_s] =
        case option
        when Array then option.map(&:to_s)
        when Hash then option.to_h { |k, v| [k.to_s, v.to_s] }
        else option.to_s
        end
    end
    @artifacts << { "command_wrapper" => [name.to_s, value] }
  end

  def installer(**values) = @artifacts << { "installer" => values }
  def artifact(source, target: nil) = add_artifact("artifact", source, target)
  def uninstall(**values) = @artifacts << { "uninstall" => values }
  # `zap :not_required` is Homebrew's explicit "nothing to clean up" marker;
  # Homebrew reports it as an empty zap list.
  def zap(exemption = nil, **values)
    if exemption.nil?
      @artifacts << { "zap" => values }
    elsif exemption == :not_required && values.empty?
      @artifacts << { "zap" => [] }
    else
      raise ArgumentError, "zap requires either directives or only :not_required"
    end
  end
  def preflight_steps(&block) = add_flight_steps("preflight_steps", &block)
  def postflight_steps(&block) = add_flight_steps("postflight_steps", &block)
  def preflight(*) = @artifacts << { "preflight" => nil }
  def postflight(*) = @artifacts << { "postflight" => nil }
  def uninstall_preflight(*) = @artifacts << { "uninstall_preflight" => nil }
  def uninstall_postflight(*) = @artifacts << { "uninstall_postflight" => nil }
  # mise never runs uninstall steps, so record only that the cask has them
  # (prune skips such a cask) and leave the block unevaluated.
  def uninstall_preflight_steps(*) = @artifacts << { "uninstall_preflight_steps" => nil }
  def uninstall_postflight_steps(*) = @artifacts << { "uninstall_postflight_steps" => nil }

  def language(code = nil, default: false, &block)
    if code
      @languages[code.to_s] = instance_eval(&block)
      @default_language = code.to_s if default
      return
    end
    @languages[@default_language] || @languages.values.first
  end

  def on_system_conditional(values)
    values[OS.mac? ? :macos : :linux] || values[OS.mac? ? "macos" : "linux"]
  end

  def on_arm(&block)
    instance_eval(&block) if Hardware::CPU.arm?
  end

  def on_intel(&block)
    instance_eval(&block) if Hardware::CPU.intel?
  end

  def on_macos(&block)
    instance_eval(&block) if OS.mac?
  end

  def on_linux(&block)
    instance_eval(&block) if OS.linux?
  end

  def on_system(*systems, macos: nil, &block)
    run = systems.include?(:linux) && OS.linux?
    run ||= OS.mac? && macos && macos_condition_matches?(macos)
    instance_eval(&block) if run && block
  end

  MacOSVersion::SYMBOLS.each_key do |release|
    define_method(:"on_#{release}") do |comparison = nil, &block|
      next unless OS.mac? && block
      host = MacOSVersion.host
      target = MacOSVersion.from_symbol(release)
      matches = case comparison
                when :or_older then host <= target || host.same_release?(target)
                when :or_newer then host >= target
                else host.same_release?(target)
                end
      instance_eval(&block) if matches
    end
  end

  def macos_condition_matches?(condition)
    value = condition.to_s
    base, comparison = if value.end_with?("_or_older")
      [value.delete_suffix("_or_older"), :or_older]
    elsif value.end_with?("_or_newer")
      [value.delete_suffix("_or_newer"), :or_newer]
    else
      [value, :==]
    end
    host = MacOSVersion.host
    target = MacOSVersion.from_symbol(base)
    case comparison
    when :or_older then host <= target || host.same_release?(target)
    when :or_newer then host >= target
    else host.same_release?(target)
    end
  end
  private :macos_condition_matches?

  def name(*) = nil
  def desc(*) = nil
  def homepage(*) = nil
  def livecheck(*) = nil
  def caveats(*) = nil
  def container(nested: nil, type: nil)
    @container = { "nested" => nested&.to_s, "type" => type&.to_s }
  end
  def deprecate!(**) = nil
  def disable!(**) = nil
  def no_autobump!(*) = nil

  def to_h
    raise "cask has no version" if @version.nil?
    raise "cask has no URL" if @url.to_s.empty?
    {
      "token" => @token,
      "version" => @version.to_s,
      "auto_updates" => @auto_updates,
      "url" => @url,
      "container" => @container,
      "sha256" => @sha256,
      "artifacts" => @artifacts,
      "depends_on" => {
        "formula" => @formula_dependencies,
        "cask" => @cask_dependencies,
        "macos" => @macos,
        "maximum_macos" => @maximum_macos,
        "arch" => @arch_requirement.empty? ? nil : @arch_requirement
      },
      "conflicts_with" => { "cask" => @conflicting_casks },
      "ruby_source_path" => ENV.fetch("MISE_BREW_SOURCE_PATH"),
      "ruby_source_checksum" => { "sha256" => ENV.fetch("MISE_BREW_SOURCE_CHECKSUM") },
      "tap_git_head" => ENV.fetch("MISE_BREW_TAP_COMMIT")
    }
  end

  def method_missing(name, *, &block)
    raise "unsupported cask metadata DSL `#{name}`"
  end

  def respond_to_missing?(*) = true

  private

  # Homebrew's API form of `depends_on macos:`, such as `{">=" => ["14"]}`. A
  # release that is not known here keeps its name, which the Rust side refuses.
  def macos_requirement(value, comparator)
    values = Array(value)
    first = values.first
    return {} if first == :any
    return { "==" => values.map { |release| macos_release(release) } } if values.size > 1
    return { comparator => [macos_release(first)] } if first.is_a?(Symbol)
    if (match = first.to_s.match(/\A\s*(<|>|[=<>]=)\s*:?(\S+)\s*\z/))
      return { match[1] => [macos_release(match[2])] }
    end
    { "==" => [macos_release(first)] }
  end

  def macos_release(release) = MacOSVersion::SYMBOLS.fetch(release.to_s.to_sym, release.to_s)

  # Likewise for `depends_on arch:`, such as `{"type" => "arm", "bits" => 64}`.
  def arch_requirement(arch)
    name = arch.to_s.downcase.delete_prefix(":").tr("-", "_")
    type = { "x86_64" => "intel", "arm64" => "arm" }.fetch(name, name)
    { "type" => type, "bits" => 64 }
  end

  def add_flight_steps(kind, &block)
    collector = CaskFlightSteps.new(self)
    collector.instance_eval(&block)
    @artifacts << { kind => [{ "steps" => collector.steps }] }
  end

  def add_artifact(kind, source, target)
    value = [source.to_s]
    value << { "target" => target.to_s } unless target.nil?
    @artifacts << { kind => value }
  end
end

def cask(token, &block)
  $mise_cask_metadata = CaskMetadata.new(token)
  $mise_cask_metadata.instance_eval(&block)
end

eval(STDIN.read.force_encoding("UTF-8"), TOPLEVEL_BINDING, CASK_FILE, 1)
metadata = $mise_cask_metadata
raise "no cask block found" if metadata.nil?
expected = ENV.fetch("MISE_BREW_TOKEN")
raise "expected cask #{expected}, got #{metadata.token}" if metadata.token != expected
puts JSON.generate(metadata.to_h)
