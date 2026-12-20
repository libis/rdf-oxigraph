require_relative "test_helper"
require "tmpdir"

# Large files: read, sorted on disk, cut into batches and checked (bulk.rs).
class TestBulk < Minitest::Test
  TYPE = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".freeze

  def prepare(*texts, **options)
    Dir.mktmpdir do |dir|
      paths = texts.each_with_index.map { |text, i| File.join(dir, "in#{i}").tap { |path| File.binwrite(path, text) } }
      work = File.join(dir, "work").tap { |path| Dir.mkdir(path) }
      result = RDF::Oxigraph.bulk_prepare(paths, work, options.transform_keys(&:to_s))
      files = Dir.children(work).to_h { |name| [name, File.read(File.join(work, name), encoding: "UTF-8")] }
      yield result, files, work
    end
  end

  # With the least memory there are many runs to merge, more than at once.
  def test_sorts_on_disk_without_duplicates
    lines = Array.new(60_000) { |i| "<http://x.test/#{(i * 7919) % 10_007}> <http://x.test/p#{i % 3}> \"v\u00e9 #{i % 5} #{'x' * 150}\" .\n" }
    prepare(lines.join, memory: 1, batch_triples: 100) do |result, files, work|
      assert_equal lines.uniq.sort_by(&:b).join, files["sorted.nt"]
      assert_equal [lines.size, lines.uniq.size, 10_007], result.values_at("read", "triples", "subjects")
      assert_empty Dir.glob("#{work}/*.run")
      seen = {}
      result["batches"].each_with_index do |(at, bytes, _, _, triples), i|
        part = files["sorted.nt"].byteslice(at, bytes).lines
        assert_equal triples, part.size
        part.map { |l| l[/\A\S+/] }.uniq.each { |s| refute seen.key?(s), "a subject in two batches"; seen[s] = i }
      end
      assert_equal 10_007, seen.size
    end
  end

  def test_links_get_the_types_of_what_they_point_to
    text = "<http://x/a> <http://x/p> <http://x/b>, <http://x/gone> .\n<http://x/b> a <http://x/T>, <http://x/U> .\n<http://x/c> <http://x/p> <http://x/b> .\n"
    prepare(text, batch_triples: 1, class_prefix: "urn:c:") do |result, files|
      parts = result["batches"].map { |_, _, at, bytes, _| files["links.nt"].byteslice(at, bytes) }
      types = "<http://x/b> #{TYPE} <urn:c:http://x/T> .\n<http://x/b> #{TYPE} <urn:c:http://x/U> .\n"
      assert_equal [types, "", types], parts
    end
  end

  def test_rewrites_resolves_and_reports
    text = "\xEF\xBB\xBF@base <> .\n<a> <http://old/p> <http://old/o>, \"http://old/o\", 99999999999999999999, 9223372036854775807 .\n<http://other/x> <http://old/p> 1 .\n"
    prepare(text, base: "http://new/", rewrite: ["http://old/", "http://new/"], namespace: "http://new/") do |result, files|
      assert_includes files["sorted.nt"], "<http://new/a> <http://new/p> <http://new/o> .\n"
      assert_includes files["sorted.nt"], "\"http://old/o\""
      assert_equal ["http://other/x\n", "http://new/a\thttp://new/p\t99999999999999999999\n"], files.values_at("outside.txt", "integers.tsv")
      assert_equal [1, 1], result.values_at("outside", "integers")
    end
  end

  def test_blank_nodes_and_errors
    prepare("<http://x/a> <http://x/p> [] .") { |result, _| assert result["blank_nodes"] }
    error = assert_raises(RuntimeError) { prepare("<http://x/a> <http://x/p> .\n") {} }
    assert_match(/\Asyntax: .*line 1/, error.message)
  end

  def test_check_gives_the_findings_of_the_batch_only
    shapes = RDF::Oxigraph::BulkShapes.new(TestBulk::SHAPES, "turtle")
    prepare("<http://x/a> a <http://x/T> .\n<http://x/b> a <http://x/T> ; <http://x/n> 1 .\n", batch_triples: 1) do |result, files, work|
      found = result["batches"].map { |batch| shapes.check(work, batch, "").map { |focus, _, message| [focus, message] } }
      assert_equal [[["http://x/a", "MinCount(1) not satisfied"]], []], found
      assert_equal 1, shapes.check_all(files["sorted.nt"]).size
    end
  end

  SHAPES = <<~TTL.freeze
    @prefix sh: <http://www.w3.org/ns/shacl#> .
    <http://x/S> a sh:NodeShape ; sh:targetClass <http://x/T> ; sh:property [ sh:path <http://x/n> ; sh:minCount 1 ] .
  TTL
end
