# The Gemfile that mise has Bundler look for newer releases with. It is the
# project's own, but the gems listed in `requirements` take any newer release.
# Bundler still applies the project's sources, credentials and Ruby version.
#
# Each line of `requirements` is a line number of the Gemfile, a name, the
# versions as they are there and the ones to ask for. What the Gemfile did goes
# to `calls`, so that mise only edits what Bundler has read.
project = File.expand_path(ENV.fetch("MISE_GEMFILE"))
wanted = File.readlines(File.join(__dir__, "requirements"), chomp: true).to_h do |line|
  number, name, versions, relaxed = line.split("\t", -1)
  [[number.to_i, name], [versions.split(","), relaxed.split(",")]]
end
calls = File.open(File.join(__dir__, "calls"), "w")
calls.sync = true
local = %w[git github gist bitbucket path]

define_singleton_method(:gem) do |name, *args|
  options = args.last.is_a?(Hash) ? args.pop : {}
  versions = args.flatten.map(&:to_s)
  at = caller_locations(1, 1).first
  own = at.path == project
  elsewhere = @source.is_a?(Bundler::Source::Path) ||
    options.any? { |key, _| local.include?(key.to_s) || @git_sources.key?(key.to_s) }
  known, relaxed = wanted[[at.lineno, name.to_s]] if own
  if known == versions && !elsewhere
    calls.puts "#{at.lineno}\t#{name}\trelaxed"
    args = relaxed
  elsif !versions.empty? && !elsewhere && at.path.start_with?(File.join(File.dirname(project), ""))
    calls.puts "#{at.lineno}\t#{name}\t#{own ? "computed" : at.path}"
  end
  super(name, *args, options)
end

# Older releases of Bundler look for this file next to the outermost Gemfile.
define_singleton_method(:ruby) do |*args|
  options = args.last.is_a?(Hash) ? args.pop : {}
  options = options.merge(file: File.expand_path(options[:file], File.dirname(project))) if options[:file]
  super(*args, options)
end

eval_gemfile project
