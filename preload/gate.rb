# nodoka: loaded into every Ruby process through RUBYOPT. A test run an agent starts (rspec,
# `rails test`, `rake spec`) waits here while memory is short and enough test runs are going,
# before any test code loads, so no test timer runs while it waits. The helper decides who goes:
# it deletes gate/<pid>. Never longer than 10 minutes, and not at all once the helper stops.
# Ruby 2.6 too (macOS's own). It must never raise.
begin
  lambda do
    env = ENV
    return if env['NODOKA_OFF'] == '1' || env['NODOKA_GATED']
    name = File.basename($0.to_s)
    args = ARGV
    if name == 'bundle' && args[0] == 'exec'
      name = File.basename(args[1].to_s)
      args = args[2..-1] || []
    end
    test = name == 'rspec' || (%w[rails rake].include?(name) && args[0].to_s =~ /\A(t\z|test|spec)/)
    return unless test
    return if [$stdin, $stdout, $stderr].any? { |io| io.tty? } # a terminal's: someone is watching
    env['NODOKA_GATED'] = '1' # what it starts never waits
    home = env['NODOKA_HOME'] || File.join(env['HOME'] || Dir.home, '.nodoka')
    pressure = File.join(home, 'pressure')
    fresh = lambda { (Time.now - File.mtime(pressure)) < 30 rescue false }
    return if File.exist?(File.join(home, 'off')) || !fresh.call || File.read(pressure).to_i < 4
    dir = File.join(home, 'gate')
    file = File.join(dir, Process.pid.to_s)
    Dir.mkdir(dir) rescue nil # another run made it first
    File.write(file, '')
    begin
      ends = Time.now + 600
      sleep 0.25 while File.exist?(file) && fresh.call && Time.now < ends
    ensure
      File.delete(file) if File.exist?(file)
    end
  end.call
rescue StandardError # Ctrl-C or an agent's stop still ends it
  nil
end
