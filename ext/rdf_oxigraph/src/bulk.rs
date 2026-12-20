//! Large Turtle / N-Triples files with flat memory: read, sorted by subject on
//! disk, cut into batches of whole subjects, and checked against SHACL one
//! batch at a time.
//!
//! `bulk_prepare` writes into a folder:
//!   sorted.nt      every triple once, as N-Triples, sorted: a subject's lines
//!                  are together. The batches are byte ranges of it.
//!   links.nt       per batch (byte ranges), the types of every IRI its triples
//!                  point to, as `<o> rdf:type <class_prefix + type> .`
//!   outside.txt    subjects outside `namespace`, one a line
//!   integers.tsv   integers past 64 bits: subject, predicate, value
//!   subclasses.nt  the data's own rdfs:subClassOf triples
//!
//! Why a class prefix: a batch needs the type of a record it links to, or
//! sh:class fails. With its real type, that record would be a target itself and
//! be judged without its properties. The prefixed class satisfies sh:class (the
//! caller gives the shapes and the class tree the same prefix) and is no target.

use crate::{err, rudof_format};
use magnus::{block::Proc, Error, RArray, RHash, Ruby};
use oxigraph::io::{RdfFormat, RdfParseError, RdfParser};
use oxigraph::model::{GraphName, NamedOrBlankNode, Term};
use rayon::slice::ParallelSliceMut;
use rudof_rdf::rdf_impl::{OxigraphInMemory, ReaderMode};
use shacl::ir::IRSchema;
use shacl::validator::processor::{GraphValidation, ShaclProcessor};
use shacl::validator::store::{Graph as ShaclGraph, ShaclDataManager};
use shacl::validator::{ShaclConfig, ShaclValidationMode};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const SUBCLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const INTEGERS: [&str; 13] = [
    "integer",
    "long",
    "int",
    "short",
    "byte",
    "nonNegativeInteger",
    "positiveInteger",
    "nonPositiveInteger",
    "negativeInteger",
    "unsignedLong",
    "unsignedInt",
    "unsignedShort",
    "unsignedByte",
];
const IO_BUFFER: usize = 1 << 17;
/// Runs merged at once (each an open file with a buffer).
const FAN_IN: usize = 128;
/// A batch also closes past this many bytes (long texts).
const BATCH_BYTES: u64 = 64 << 20;
const REPORT_EVERY: u64 = 250_000;

// ---------- sorting on disk ----------

/// Byte strings sorted with a fixed amount of memory: full buffers go to disk
/// as sorted runs, which `finish` merges. Duplicates are dropped.
struct Sorter {
    dir: PathBuf,
    name: &'static str,
    memory: usize,
    arena: Vec<u8>,
    index: Vec<(u32, u32)>,
    runs: Vec<PathBuf>,
    made: usize,
}

struct Run {
    reader: BufReader<File>,
    path: PathBuf,
}

impl Run {
    fn open(path: &Path) -> io::Result<Self> {
        Ok(Run { reader: BufReader::with_capacity(IO_BUFFER, File::open(path)?), path: path.to_owned() })
    }

    /// The next item into `item`; false at the end.
    fn next(&mut self, item: &mut Vec<u8>) -> io::Result<bool> {
        if self.reader.fill_buf()?.is_empty() {
            return Ok(false);
        }
        let mut size = [0u8; 4];
        self.reader.read_exact(&mut size)?;
        item.resize(u32::from_le_bytes(size) as usize, 0);
        self.reader.read_exact(item)?;
        Ok(true)
    }
}

fn write_item(out: &mut impl Write, item: &[u8]) -> io::Result<()> {
    out.write_all(&(item.len() as u32).to_le_bytes())?;
    out.write_all(item)
}

impl Sorter {
    fn new(dir: &Path, name: &'static str, memory: usize) -> Self {
        Sorter {
            dir: dir.to_owned(),
            name,
            memory: memory.clamp(1 << 16, 2 << 30),
            arena: Vec::new(),
            index: Vec::new(),
            runs: Vec::new(),
            made: 0,
        }
    }

    fn push(&mut self, item: &[u8]) -> io::Result<()> {
        let used = self.arena.len() + self.index.len() * 8;
        if !self.index.is_empty() && used + item.len() + 8 > self.memory {
            self.spill()?;
        }
        self.index.push((self.arena.len() as u32, item.len() as u32));
        self.arena.extend_from_slice(item);
        Ok(())
    }

    fn run_path(&mut self) -> PathBuf {
        self.made += 1;
        self.dir.join(format!("{}-{}.run", self.name, self.made))
    }

    fn sort_buffer(&mut self) {
        let arena = &self.arena;
        let at = |i: &(u32, u32)| &arena[i.0 as usize..i.0 as usize + i.1 as usize];
        self.index.par_sort_unstable_by(|a, b| at(a).cmp(at(b)));
        self.index.dedup_by(|a, b| at(a) == at(b));
    }

    fn spill(&mut self) -> io::Result<()> {
        self.sort_buffer();
        let path = self.run_path();
        let mut out = BufWriter::with_capacity(IO_BUFFER, File::create(&path)?);
        for &(at, len) in &self.index {
            write_item(&mut out, &self.arena[at as usize..at as usize + len as usize])?;
        }
        out.flush()?;
        self.arena.clear();
        self.index.clear();
        self.runs.push(path);
        Ok(())
    }

    /// Every item once, in order. The runs are removed.
    fn finish<E: From<io::Error>>(mut self, mut each: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
        if self.runs.is_empty() {
            self.sort_buffer();
            for &(at, len) in &self.index {
                each(&self.arena[at as usize..at as usize + len as usize])?;
            }
            return Ok(());
        }
        if !self.index.is_empty() {
            self.spill()?;
        }
        self.arena = Vec::new();
        self.index = Vec::new();
        while self.runs.len() > FAN_IN {
            let some: Vec<PathBuf> = self.runs.drain(..FAN_IN).collect();
            let path = self.run_path();
            let mut out = BufWriter::with_capacity(IO_BUFFER, File::create(&path)?);
            merge(&some, |item| write_item(&mut out, item))?;
            out.flush()?;
            self.runs.push(path);
        }
        merge(&self.runs, each)
    }
}

fn merge<E: From<io::Error>>(paths: &[PathBuf], mut each: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
    let mut runs = paths.iter().map(|p| Run::open(p)).collect::<io::Result<Vec<_>>>()?;
    let mut heap = BinaryHeap::new();
    for (i, run) in runs.iter_mut().enumerate() {
        let mut item = Vec::new();
        if run.next(&mut item)? {
            heap.push(Reverse((item, i)));
        }
    }
    let mut last: Option<Vec<u8>> = None;
    while let Some(Reverse((item, i))) = heap.pop() {
        let mut spare = match last.take() {
            Some(previous) if previous == item => previous,
            Some(previous) => {
                each(&item)?;
                previous
            }
            None => {
                each(&item)?;
                Vec::new()
            }
        };
        if runs[i].next(&mut spare)? {
            heap.push(Reverse((spare, i)));
        }
        last = Some(item);
    }
    for run in &runs {
        fs::remove_file(&run.path)?;
    }
    Ok(())
}

// ---------- reading ----------

/// The file, unpacked when it is gzipped, without a byte order mark.
fn open_input(path: &str) -> io::Result<Box<dyn Read>> {
    let mut file = BufReader::with_capacity(IO_BUFFER, File::open(path)?);
    let gzipped = file.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let mut reader: Box<dyn BufRead> = if gzipped {
        Box::new(BufReader::with_capacity(IO_BUFFER, flate2::bufread::MultiGzDecoder::new(file)))
    } else {
        Box::new(file)
    };
    // A short first read must not hide the mark.
    let mut head = [0u8; 3];
    let mut n = 0;
    while n < 3 {
        let got = reader.read(&mut head[n..])?;
        if got == 0 {
            break;
        }
        n += got;
    }
    let start = if &head[..n] == b"\xEF\xBB\xBF" { Vec::new() } else { head[..n].to_vec() };
    Ok(Box::new(Cursor::new(start).chain(reader)))
}

struct Rewrite(Option<(String, String)>);

impl Rewrite {
    fn apply(&self, iri: &str, out: &mut Vec<u8>) {
        out.push(b'<');
        match &self.0 {
            Some((from, to)) if iri.starts_with(from.as_str()) => {
                out.extend_from_slice(to.as_bytes());
                out.extend_from_slice(iri[from.len()..].as_bytes());
            }
            _ => out.extend_from_slice(iri.as_bytes()),
        }
        out.push(b'>');
    }
}

fn past_64_bits(datatype: &str, value: &str) -> bool {
    let Some(name) = datatype.strip_prefix(XSD) else { return false };
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    INTEGERS.contains(&name)
        && digits.len() >= 19
        && digits.bytes().all(|b| b.is_ascii_digit())
        && value.parse::<i64>().is_err()
}

/// `<s> <p> o .` cut into its three terms.
fn terms(line: &[u8]) -> (&[u8], &[u8], &[u8]) {
    let s = memchr::memchr(b'>', line).map_or(line.len(), |i| i + 1);
    let rest = &line[s + 1..];
    let p = memchr::memchr(b'>', rest).map_or(rest.len(), |i| i + 1);
    (&line[..s], &rest[..p], &rest[p + 1..line.len() - s - 1 - 2])
}

fn bare(term: &[u8]) -> &[u8] {
    &term[1..term.len() - 1]
}

// ---------- prepare ----------

struct Batch {
    at: u64,
    bytes: u64,
    triples: u64,
    links_at: u64,
    links_bytes: u64,
}

fn create(dir: &Path, name: &str) -> Result<BufWriter<File>, Error> {
    Ok(BufWriter::with_capacity(IO_BUFFER, File::create(dir.join(name)).map_err(err)?))
}

fn option<T: magnus::TryConvert>(options: &RHash, key: &str) -> Result<Option<T>, Error> {
    options.lookup(key)
}

/// An `io::Error` inside the sorters' callbacks, or a Ruby one (the progress block).
struct Stop(Error);
impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Self {
        Stop(err(e))
    }
}

/// bulk_prepare(paths, dir, options) { |phase, done, total| } -> Hash
///
/// options (string keys): base, rewrite ([from, to]), namespace, ignore (a
/// subject left out of the counts), class_prefix, batch_triples, memory (bytes
/// for sorting).
///
/// { "blank_nodes" => true } as soon as a blank node is met: such a file cannot
/// be cut by subject. A syntax error or bytes that are not UTF-8 raise.
pub fn bulk_prepare(paths: Vec<String>, dir: String, options: RHash) -> Result<RHash, Error> {
    let ruby = Ruby::get().map_err(err)?;
    let block: Option<Proc> = ruby.block_given().then(|| ruby.block_proc()).transpose()?;
    let tell = |phase: &str, done: u64, total: u64| -> Result<(), Error> {
        if let Some(block) = &block {
            block.call::<_, magnus::Value>((phase, done, total))?;
        }
        Ok(())
    };
    let dir = PathBuf::from(dir);
    let base: Option<String> = option(&options, "base")?;
    let rewrite = Rewrite(option::<(String, String)>(&options, "rewrite")?);
    let namespace: Option<String> = option(&options, "namespace")?;
    let ignore: Option<String> = option(&options, "ignore")?;
    let class_prefix: String = option(&options, "class_prefix")?.unwrap_or_default();
    let batch_triples: u64 = option(&options, "batch_triples")?.unwrap_or(50_000);
    let memory: usize = option(&options, "memory")?.unwrap_or(256 << 20);

    // 1. Read.
    let mut sorter = Sorter::new(&dir, "triples", memory);
    let mut read: u64 = 0;
    let mut line = Vec::new();
    for path in &paths {
        let mut parser = RdfParser::from_format(RdfFormat::Turtle);
        if let Some(base) = &base {
            parser = parser.with_base_iri(base).map_err(err)?;
        }
        for quad in parser.for_reader(open_input(path).map_err(err)?) {
            let quad = quad.map_err(|e| match e {
                RdfParseError::Io(e) => err(format!("read: {e}")),
                RdfParseError::Syntax(e) => err(format!("syntax: {e}")),
            })?;
            debug_assert_eq!(quad.graph_name, GraphName::DefaultGraph);
            line.clear();
            match (&quad.subject, &quad.object) {
                (NamedOrBlankNode::BlankNode(_), _) | (_, Term::BlankNode(_)) => {
                    let out = ruby.hash_new();
                    out.aset("blank_nodes", true)?;
                    return Ok(out);
                }
                (NamedOrBlankNode::NamedNode(s), o) => {
                    rewrite.apply(s.as_str(), &mut line);
                    line.push(b' ');
                    rewrite.apply(quad.predicate.as_str(), &mut line);
                    line.push(b' ');
                    match o {
                        Term::NamedNode(o) => rewrite.apply(o.as_str(), &mut line),
                        Term::Literal(o) => write!(line, "{o}").map_err(err)?,
                        _ => return Err(err("syntax: triple terms (RDF 1.2) are not supported")),
                    }
                }
            }
            line.extend_from_slice(b" .");
            sorter.push(&line).map_err(err)?;
            read += 1;
            if read % REPORT_EVERY == 0 {
                tell("reading", read, 0)?;
            }
        }
    }

    // 2. Sort, cut into batches, and note what the check asks about.
    let mut sorted = create(&dir, "sorted.nt")?;
    let mut types = create(&dir, "types.tmp")?;
    let mut outside = create(&dir, "outside.txt")?;
    let mut integers = create(&dir, "integers.tsv")?;
    let mut subclasses = create(&dir, "subclasses.nt")?;
    let mut links = Sorter::new(&dir, "links", memory / 2);
    let mut batches: Vec<Batch> = Vec::new();
    let (mut at, mut triples, mut subjects) = (0u64, 0u64, 0u64);
    let (mut outside_count, mut integer_count) = (0u64, 0u64);
    let mut subject: Vec<u8> = Vec::new();
    let mut link = Vec::new();
    tell("sorting", 0, read)?;
    sorter
        .finish(|line| -> Result<(), Stop> {
            let (s, p, o) = terms(line);
            if s != subject.as_slice() {
                subject.clear();
                subject.extend_from_slice(s);
                let iri = bare(s);
                if ignore.as_ref().map_or(true, |i| i.as_bytes() != iri) {
                    subjects += 1;
                    if namespace.as_ref().is_some_and(|n| !iri.starts_with(n.as_bytes())) {
                        outside_count += 1;
                        outside.write_all(iri)?;
                        outside.write_all(b"\n")?;
                    }
                }
                if batches.last().map_or(true, |b| b.triples >= batch_triples || b.bytes >= BATCH_BYTES) {
                    batches.push(Batch { at, bytes: 0, triples: 0, links_at: 0, links_bytes: 0 });
                }
            }
            sorted.write_all(line)?;
            sorted.write_all(b"\n")?;
            let size = line.len() as u64 + 1;
            at += size;
            triples += 1;
            let number = batches.len() as u32 - 1;
            let batch = batches.last_mut().expect("a batch is open");
            batch.bytes += size;
            batch.triples += 1;

            if o[0] == b'<' {
                if bare(p) == RDF_TYPE.as_bytes() {
                    types.write_all(s)?;
                    types.write_all(o)?;
                    types.write_all(b"\n")?;
                } else if bare(p) == SUBCLASS_OF.as_bytes() {
                    subclasses.write_all(line)?;
                    subclasses.write_all(b"\n")?;
                }
                link.clear();
                link.extend_from_slice(o);
                link.extend_from_slice(&number.to_be_bytes());
                links.push(&link)?;
            } else if let Some(end) = memchr::memmem::rfind(o, b"\"^^<") {
                let text = |b| std::str::from_utf8(b).unwrap_or("");
                let (value, datatype) = (text(&o[1..end]), text(&o[end + 4..o.len() - 1]));
                if past_64_bits(datatype, value) {
                    integer_count += 1;
                    for part in [bare(s), b"\t", bare(p), b"\t", value.as_bytes(), b"\n"] {
                        integers.write_all(part)?;
                    }
                }
            }
            if triples % REPORT_EVERY == 0 {
                tell("sorting", triples, read).map_err(Stop)?;
            }
            Ok(())
        })
        .map_err(|e| e.0)?;
    for file in [&mut sorted, &mut types, &mut outside, &mut integers, &mut subclasses] {
        file.flush().map_err(err)?;
    }

    // 3. Join every link to the types of the record it points to. Both lists
    // are in the order of that record's IRI.
    tell("linking", 0, 0)?;
    let mut types = BufReader::with_capacity(IO_BUFFER, File::open(dir.join("types.tmp")).map_err(err)?);
    let mut type_line = Vec::new();
    types.read_until(b'\n', &mut type_line).map_err(err)?;
    let mut target: Vec<u8> = Vec::new();
    let mut target_types: Vec<Vec<u8>> = Vec::new();
    let mut typed = Sorter::new(&dir, "typed", memory / 2);
    let mut item = Vec::new();
    links
        .finish(|link| -> Result<(), Stop> {
            let (iri, number) = link.split_at(link.len() - 4);
            if iri != target.as_slice() {
                target.clear();
                target.extend_from_slice(iri);
                target_types.clear();
                while !type_line.is_empty() {
                    let cut = memchr::memchr(b'>', &type_line).map_or(type_line.len(), |i| i + 1);
                    match type_line[..cut].cmp(iri) {
                        std::cmp::Ordering::Greater => break,
                        std::cmp::Ordering::Equal => target_types.push(type_line[cut + 1..type_line.len() - 2].to_vec()),
                        std::cmp::Ordering::Less => {}
                    }
                    type_line.clear();
                    types.read_until(b'\n', &mut type_line)?;
                }
            }
            for class in &target_types {
                item.clear();
                item.extend_from_slice(number);
                item.extend_from_slice(iri);
                write!(item, " <{RDF_TYPE}> <{class_prefix}")?;
                item.extend_from_slice(class);
                item.extend_from_slice(b"> .\n");
                typed.push(&item)?;
            }
            Ok(())
        })
        .map_err(|e| e.0)?;
    fs::remove_file(dir.join("types.tmp")).map_err(err)?;
    let mut out = create(&dir, "links.nt")?;
    let mut at = 0u64;
    typed
        .finish(|item| -> Result<(), Stop> {
            let (number, line) = item.split_at(4);
            let batch = &mut batches[u32::from_be_bytes([number[0], number[1], number[2], number[3]]) as usize];
            if batch.links_bytes == 0 {
                batch.links_at = at;
            }
            batch.links_bytes += line.len() as u64;
            at += line.len() as u64;
            out.write_all(line)?;
            Ok(())
        })
        .map_err(|e| e.0)?;
    out.flush().map_err(err)?;

    let result = ruby.hash_new();
    result.aset("blank_nodes", false)?;
    result.aset("read", read)?;
    result.aset("triples", triples)?;
    result.aset("subjects", subjects)?;
    result.aset("outside", outside_count)?;
    result.aset("integers", integer_count)?;
    let list = ruby.ary_new();
    for b in &batches {
        list.push((b.at, b.bytes, b.links_at, b.links_bytes, b.triples))?;
    }
    result.aset("batches", list)?;
    Ok(result)
}

// ---------- check ----------

/// SHACL shapes, read once for many batches.
#[magnus::wrap(class = "RDF::Oxigraph::BulkShapes", free_immediately)]
pub struct BulkShapes(IRSchema);

fn read_range(path: &Path, at: u64, bytes: u64, out: &mut Vec<u8>) -> io::Result<()> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(at))?;
    let got = file.take(bytes).read_to_end(out)?;
    if got as u64 != bytes {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("{}: cut short", path.display())));
    }
    Ok(())
}

/// [focus, path, message] of every finding about a node `keep` wants, sorted.
fn findings(schema: &IRSchema, text: Vec<u8>, keep: impl Fn(&str) -> bool) -> Result<RArray, Error> {
    let data = OxigraphInMemory::from_reader(
        &mut Cursor::new(&text),
        "data",
        &rudof_format("ntriples")?,
        None,
        &ReaderMode::default(),
    )
    .map_err(err)?;
    drop(text);
    let mut validator = GraphValidation::new(ShaclGraph::try_from(data).map_err(err)?);
    let report = validator
        .validate(schema, &ShaclValidationMode::Native, &ShaclConfig::default())
        .map_err(err)?;
    drop(validator);
    let mut found: Vec<(String, String, String)> = report
        .results()
        .iter()
        .filter_map(|r| {
            let focus = r.focus_node().to_string();
            keep(&focus).then(|| {
                let message = r.message().messages().values().cloned().collect::<Vec<_>>().join("; ");
                (focus, r.path().map(|p| format!("{p:?}")).unwrap_or_default(), message)
            })
        })
        .collect();
    drop(report);
    found.sort_unstable();
    let ruby = Ruby::get().map_err(err)?;
    let out = ruby.ary_new_capa(found.len());
    for row in found {
        out.push(row)?;
    }
    Ok(out)
}

impl BulkShapes {
    pub fn new(shapes: String, format: String) -> Result<Self, Error> {
        ShaclDataManager::load(&mut Cursor::new(shapes), "shapes", &rudof_format(&format)?, None)
            .map(BulkShapes)
            .map_err(err)
    }

    /// Checks N-Triples in one piece. Unlike shacl_validate, no readable
    /// report beside the findings: with many of them it takes the most room.
    pub fn check_all(&self, data: String) -> Result<RArray, Error> {
        findings(&self.0, data.into_bytes(), |_| true)
    }

    /// Checks one batch of `bulk_prepare`'s folder. tree: N-Triples added to it
    /// (the class tree). Returns [[focus, path, message], ...], the findings
    /// about the batch's own subjects only, sorted.
    pub fn check(&self, dir: String, batch: RArray, tree: String) -> Result<RArray, Error> {
        let [at, bytes, links_at, links_bytes, _]: [u64; 5] = batch.to_array()?;
        let dir = Path::new(&dir);
        let mut text = Vec::with_capacity((bytes + links_bytes) as usize + tree.len());
        read_range(&dir.join("sorted.nt"), at, bytes, &mut text).map_err(err)?;
        let mut links = Vec::new();
        read_range(&dir.join("links.nt"), links_at, links_bytes, &mut links).map_err(err)?;

        let mut own: HashSet<Vec<u8>> = HashSet::new();
        let mut last: &[u8] = b"";
        for line in text.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let s = bare(terms(line).0);
            if s != last {
                own.insert(s.to_vec());
                last = s;
            }
        }
        // A record of the batch has its type already.
        for line in links.split_inclusive(|b| *b == b'\n') {
            if !own.contains(bare(terms(&line[..line.len() - 1]).0)) {
                text.extend_from_slice(line);
            }
        }
        drop(links);
        text.extend_from_slice(tree.as_bytes());

        findings(&self.0, text, |focus| {
            let key = focus.strip_prefix('<').and_then(|f| f.strip_suffix('>')).unwrap_or(focus);
            own.contains(key.as_bytes())
        })
    }
}
