//! Resolution of the entire dependency graph for a project.
//!
//! This module implements the core logic in taking all contracts of a project and creating a
//! resolved graph with applied remappings for all source contracts.
//!
//! Some constraints we're working with when resolving contracts
//!
//!   1. Each file can contain several source units and can have any number of imports/dependencies
//!      (using the term interchangeably). Each dependency can declare a version range that it is
//!      compatible with, solidity version pragma.
//!   2. A dependency can be imported from any directory, see `Remappings`
//!
//! Finding all dependencies is fairly simple, we're simply doing a DFS, starting from the source
//! contracts
//!
//! ## Solc version auto-detection
//!
//! Solving a constraint graph is an NP-hard problem. The algorithm for finding the "best" solution
//! makes several assumptions and tries to find a version of "Solc" that is compatible with all
//! source files.
//!
//! The algorithm employed here is fairly simple, we simply do a DFS over all the source files and
//! find the set of Solc versions that the file and all its imports are compatible with, and then we
//! try to find a single Solc version that is compatible with all the files. This is effectively the
//! intersection of all version sets.
//!
//! By default, we prefer the highest installed solc version. An explicit input preference
//! narrows that input's compatible versions before grouping and may require a download.
//!
//! If no single version works for every input, consider inputs that require a download before
//! those with an installed compiler. Within each group, process inputs in ascending order of
//! their best version. Start a job only when none of the selected versions fit. Then assign
//! each input to the highest compatible job, which can mean an older compiler for broad ranges.
//!
//! ## Performance
//!
//! Note that this is a relatively performance-critical portion of the ethers-solc preprocessing.
//! The data that needs to be processed is proportional to the size of the dependency
//! graph, which can, depending on the project, often be quite large.
//!
//! Note that, unlike the solidity compiler, we work with the filesystem, where we have to resolve
//! remappings and follow relative paths. We're also limiting the nodes in the graph to solidity
//! files, since we're only interested in their
//! [version pragma](https://docs.soliditylang.org/en/develop/layout-of-source-files.html#version-pragma),
//! which is defined on a per source file basis.

use crate::{
    ArtifactOutput, CompilerSettings, Project, ProjectPathsConfig, SourceParser,
    compilers::{Compiler, CompilerVersion, ParsedSource},
    project::VersionedSources,
    resolver::parse::SolParser,
};
use core::fmt;
use foundry_compilers_artifacts::sources::{Source, Sources};
use foundry_compilers_core::{
    error::{Result, SolcError},
    utils,
};
use semver::{Version, VersionReq};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    io, mem,
    path::{Path, PathBuf},
};
use yansi::{Color, Paint};

pub mod parse;
mod tree;

pub use parse::SolImportAlias;
pub use tree::{Charset, TreeOptions, print};

/// Container for result of version and profile resolution of sources contained in [`Graph`].
#[derive(Debug)]
pub struct ResolvedSources<'a, C: Compiler> {
    /// Resolved set of sources.
    ///
    /// Mapping from language to a [`Vec`] of compiler inputs consisting of version, sources set
    /// and settings.
    pub sources: VersionedSources<'a, C::Language, C::Settings>,
    /// A mapping from a source file path to the primary profile name selected for it.
    ///
    /// This is required because the same source file might be compiled with multiple different
    /// profiles if it's present as a dependency for other sources. We want to keep a single name
    /// of the profile which was chosen specifically for each source so that we can default to it.
    /// Right now, this is used when generating artifact names, "primary" artifact will never have
    /// a profile suffix.
    pub primary_profiles: HashMap<PathBuf, &'a str>,
    /// Graph edges.
    pub edges: GraphEdges<C::Parser>,
}

/// The underlying edges of the graph which only contains the raw relationship data.
///
/// This is kept separate from the `Graph` as the `Node`s get consumed when the `Solc` to `Sources`
/// set is determined.
#[derive(Clone, Debug)]
pub struct GraphEdges<P: SourceParser> {
    /// The indices of `edges` correspond to the `nodes`. That is, `edges[0]`
    /// is the set of outgoing edges for `nodes[0]`.
    edges: Vec<Vec<usize>>,
    /// Reverse of `edges`. That is, `rev_edges[0]` is the set of incoming edges for `nodes[0]`.
    rev_edges: Vec<Vec<usize>>,
    /// index maps for a solidity file to an index, for fast lookup.
    indices: HashMap<PathBuf, usize>,
    /// reverse of `indices` for reverse lookup
    rev_indices: HashMap<usize, PathBuf>,
    /// the identified version requirement of a file
    versions: HashMap<usize, Option<VersionReq>>,
    /// the extracted data from the source files
    data: Vec<P::ParsedSource>,
    /// The parser which parsed `data`.
    parser: Option<P>,
    /// with how many input files we started with, corresponds to `let input_files =
    /// nodes[..num_input_files]`.
    ///
    /// Combined with the `indices` this way we can determine if a file was original added to the
    /// graph as input or was added as resolved import, see [`Self::is_input_file()`]
    num_input_files: usize,
    /// Job assigned to each input before expanding dependencies.
    input_jobs: Vec<Option<usize>>,
    jobs: Vec<(Version, String)>,
    /// tracks all imports that we failed to resolve for a file
    unresolved_imports: HashSet<(PathBuf, PathBuf)>,
    /// tracks additional include paths resolved by scanning all imports of the graph
    ///
    /// Absolute imports, like `import "src/Contract.sol"` are possible, but this does not play
    /// nice with the standard-json import format, since the VFS won't be able to resolve
    /// "src/Contract.sol" without help via `--include-path`
    resolved_solc_include_paths: BTreeSet<PathBuf>,
}

impl<P: SourceParser> Default for GraphEdges<P> {
    fn default() -> Self {
        Self {
            edges: Default::default(),
            rev_edges: Default::default(),
            indices: Default::default(),
            rev_indices: Default::default(),
            versions: Default::default(),
            data: Default::default(),
            parser: Default::default(),
            num_input_files: Default::default(),
            input_jobs: Vec::new(),
            jobs: Vec::new(),
            unresolved_imports: Default::default(),
            resolved_solc_include_paths: Default::default(),
        }
    }
}

impl<P: SourceParser> GraphEdges<P> {
    /// Returns the parser used to parse the sources.
    pub const fn parser(&self) -> &P {
        self.parser.as_ref().unwrap()
    }

    /// Returns the parser used to parse the sources.
    pub const fn parser_mut(&mut self) -> &mut P {
        self.parser.as_mut().unwrap()
    }

    /// How many files are source files
    pub const fn num_source_files(&self) -> usize {
        self.num_input_files
    }

    /// Returns an iterator over all file indices
    pub fn files(&self) -> impl Iterator<Item = usize> + '_ {
        0..self.edges.len()
    }

    /// Returns an iterator over all source file indices
    pub fn source_files(&self) -> impl Iterator<Item = usize> + '_ {
        0..self.num_input_files
    }

    /// Compiler version and profile assigned to a root. Returns `None` for dependencies
    /// and before [`Graph::into_sources_by_version`] resolves the inputs.
    pub fn input_job(&self, id: usize) -> Option<(&Version, &str)> {
        let job = self.input_jobs.get(id).copied().flatten()?;
        let (version, profile) = &self.jobs[job];
        Some((version, profile))
    }

    /// Returns an iterator over all library files
    pub fn library_files(&self) -> impl Iterator<Item = usize> + '_ {
        self.files().skip(self.num_input_files)
    }

    /// Returns all additional `--include-paths`
    pub const fn include_paths(&self) -> &BTreeSet<PathBuf> {
        &self.resolved_solc_include_paths
    }

    /// Returns all imports that we failed to resolve
    pub const fn unresolved_imports(&self) -> &HashSet<(PathBuf, PathBuf)> {
        &self.unresolved_imports
    }

    /// Returns a list of nodes the given node index points to for the given kind.
    pub fn imported_nodes(&self, from: usize) -> &[usize] {
        &self.edges[from]
    }

    /// Returns an iterator that yields all imports of a node and all their imports
    pub fn all_imported_nodes(&self, from: usize) -> impl Iterator<Item = usize> + '_ {
        NodesIter::new(from, self).skip(1)
    }

    /// Returns all files imported by the given file
    pub fn imports(&self, file: &Path) -> HashSet<&Path> {
        self.imported_files(file).collect()
    }

    /// Returns an iterator that yields all files imported by the given file, each of them once.
    pub(crate) fn imported_files(&self, file: &Path) -> impl Iterator<Item = &Path> {
        let start = self.indices.get(file).copied();
        start.into_iter().flat_map(|id| self.all_imported_nodes(id)).map(|id| self.node_path(id))
    }

    /// Returns all files that import the given file
    pub fn importers(&self, file: &Path) -> HashSet<&Path> {
        if let Some(start) = self.indices.get(file).copied() {
            self.rev_edges[start].iter().map(move |idx| &*self.rev_indices[idx]).collect()
        } else {
            HashSet::new()
        }
    }

    /// Returns true if the given file is a node of the graph.
    pub fn contains(&self, file: &Path) -> bool {
        self.indices.contains_key(file)
    }

    /// Returns the id of the given file
    pub fn node_id(&self, file: &Path) -> usize {
        self.indices[file]
    }

    /// Returns the path of the given node
    pub fn node_path(&self, id: usize) -> &Path {
        &self.rev_indices[&id]
    }

    /// Returns true if the `file` was originally included when the graph was first created and not
    /// added when all `imports` were resolved
    pub fn is_input_file(&self, file: &Path) -> bool {
        if let Some(idx) = self.indices.get(file).copied() {
            idx < self.num_input_files
        } else {
            false
        }
    }

    /// Returns the `VersionReq` for the given file
    pub fn version_requirement(&self, file: &Path) -> Option<&VersionReq> {
        self.indices.get(file).and_then(|idx| self.versions.get(idx)).and_then(Option::as_ref)
    }

    /// Returns the parsed source data for the given file
    pub fn get_parsed_source(&self, file: &Path) -> Option<&P::ParsedSource>
    where
        P: SourceParser,
    {
        self.indices.get(file).and_then(|idx| self.data.get(*idx))
    }
}

/// Represents a fully-resolved solidity dependency graph.
///
/// Each node in the graph is a file and edges represent dependencies between them.
///
/// See also <https://docs.soliditylang.org/en/latest/layout-of-source-files.html?highlight=import#importing-other-source-files>
#[derive(Debug)]
pub struct Graph<P: SourceParser = SolParser> {
    /// all nodes in the project, a `Node` represents a single file
    pub nodes: Vec<Node<P::ParsedSource>>,
    /// relationship of the nodes
    edges: GraphEdges<P>,
    /// the root of the project this graph represents
    root: PathBuf,
}

type L<P> = <<P as SourceParser>::ParsedSource as ParsedSource>::Language;

impl<P: SourceParser> Graph<P> {
    /// Returns the parser used to parse the sources.
    pub const fn parser(&self) -> &P {
        self.edges.parser()
    }

    /// Print the graph to `StdOut`
    pub fn print(&self) {
        self.print_with_options(Default::default())
    }

    /// Print the graph to `StdOut` using the provided `TreeOptions`
    pub fn print_with_options(&self, opts: TreeOptions) {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        tree::print(self, &opts, &mut out).expect("failed to write to stdout.")
    }

    /// Returns a list of nodes the given node index points to for the given kind.
    pub fn imported_nodes(&self, from: usize) -> &[usize] {
        self.edges.imported_nodes(from)
    }

    /// Returns an iterator that yields all imports of a node and all their imports
    pub fn all_imported_nodes(&self, from: usize) -> impl Iterator<Item = usize> + '_ {
        self.edges.all_imported_nodes(from)
    }

    /// Returns `true` if the given node has any outgoing edges.
    pub(crate) fn has_outgoing_edges(&self, index: usize) -> bool {
        !self.edges.edges[index].is_empty()
    }

    /// Returns all the resolved files and their index in the graph.
    pub const fn files(&self) -> &HashMap<PathBuf, usize> {
        &self.edges.indices
    }

    /// Returns `true` if the graph is empty.
    pub const fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Gets a node by index.
    ///
    /// # Panics
    ///
    /// if the `index` node id is not included in the graph
    pub fn node(&self, index: usize) -> &Node<P::ParsedSource> {
        &self.nodes[index]
    }

    pub(crate) fn display_node(&self, index: usize) -> DisplayNode<'_, P::ParsedSource> {
        DisplayNode { node: self.node(index), root: &self.root }
    }

    /// Returns an iterator that yields all nodes of the dependency tree that the given node id
    /// spans, starting with the node itself.
    ///
    /// # Panics
    ///
    /// if the `start` node id is not included in the graph
    pub fn node_ids(&self, start: usize) -> impl Iterator<Item = usize> + '_ {
        NodesIter::new(start, &self.edges)
    }

    /// Same as `Self::node_ids` but returns the actual `Node`
    pub fn nodes(&self, start: usize) -> impl Iterator<Item = &Node<P::ParsedSource>> + '_ {
        self.node_ids(start).map(move |idx| self.node(idx))
    }

    fn split(self) -> (Vec<(PathBuf, Source)>, GraphEdges<P>) {
        let Self { nodes, mut edges, .. } = self;
        // need to move the extracted data to the edges, essentially splitting the node so we have
        // access to the data at a later stage in the compile pipeline
        let mut sources = Vec::new();
        for (idx, node) in nodes.into_iter().enumerate() {
            let Node { path, source, data } = node;
            sources.push((path, source));
            let idx2 = edges.data.len();
            edges.data.push(data);
            assert_eq!(idx, idx2);
        }

        (sources, edges)
    }

    /// Consumes the `Graph`, effectively splitting the `nodes` and the `GraphEdges` off and
    /// returning the `nodes` converted to `Sources`
    pub fn into_sources(self) -> (Sources, GraphEdges<P>) {
        let (sources, edges) = self.split();
        (sources.into_iter().collect(), edges)
    }

    /// Returns an iterator that yields only those nodes that represent input files.
    /// See `Self::resolve_sources`
    /// This won't yield any resolved library nodes
    pub fn input_nodes(&self) -> impl Iterator<Item = &Node<P::ParsedSource>> {
        self.nodes.iter().take(self.edges.num_input_files)
    }

    /// Returns all files imported by the given file
    pub fn imports(&self, path: &Path) -> HashSet<&Path> {
        self.edges.imports(path)
    }

    /// Resolves a number of sources within the given config
    #[instrument(name = "Graph::resolve_sources", skip_all)]
    pub fn resolve_sources(
        paths: &ProjectPathsConfig<<P::ParsedSource as ParsedSource>::Language>,
        mut sources: Sources,
    ) -> Result<Self> {
        // The cache relies on the absolute paths relative to the project root as cache keys.
        sources.make_absolute(&paths.root);

        let mut parser = P::new(paths.with_language_ref());

        // we start off by reading all input files, which includes all solidity files from the
        // source and test folder
        let mut unresolved: VecDeque<_> = parser.parse_sources(&mut sources)?.into();

        // identifiers of all resolved files
        let mut index: HashMap<_, _> =
            unresolved.iter().enumerate().map(|(idx, (p, _))| (p.clone(), idx)).collect();

        let num_input_files = unresolved.len();

        // contains the files and their dependencies
        let mut nodes = Vec::with_capacity(unresolved.len());
        let mut rev_edges = Vec::with_capacity(unresolved.len());

        // tracks additional paths that should be used with `--include-path`, these are libraries
        // that use absolute imports like `import "src/Contract.sol"`
        let mut resolved_solc_include_paths = BTreeSet::new();
        resolved_solc_include_paths.insert(paths.root.clone());

        // keep track of all unique paths that we failed to resolve to not spam the reporter with
        // the same path
        let mut unresolved_imports = HashSet::new();

        // Resolve a breadth-first layer before parsing its new imports together.
        let mut edges = Vec::with_capacity(unresolved.len());
        while !unresolved.is_empty() {
            let mut pending_edges = Vec::new();
            let mut pending = Vec::new();
            let mut importers = HashMap::<PathBuf, Vec<(PathBuf, PathBuf)>>::new();
            while let Some((path, node)) = unresolved.pop_front() {
                let mut resolved_imports = Vec::new();
                let Some(cwd) = path.parent() else { continue };
                for import_path in
                    node.data.resolve_imports(paths, &mut resolved_solc_include_paths)?
                {
                    match paths.resolve_import_and_include_paths(
                        cwd,
                        &import_path,
                        &mut resolved_solc_include_paths,
                    ) {
                        Ok(target) => {
                            if !index.contains_key(&target) {
                                importers
                                    .entry(target.clone())
                                    .or_insert_with(|| {
                                        pending.push(target.clone());
                                        Vec::new()
                                    })
                                    .push((import_path, node.path.clone()));
                            }
                            resolved_imports.push(target);
                        }
                        Err(err) => {
                            unresolved_imports.insert((import_path.clone(), node.path.clone()));
                            trace!(
                                "failed to resolve import component {:?} for {:?}",
                                err, node.path
                            );
                        }
                    }
                }
                nodes.push(node);
                pending_edges.push(resolved_imports);
                rev_edges.push(Vec::new());
            }
            let parsed = parser.read_all(&pending);
            for (path, result) in pending.into_iter().zip(parsed) {
                match result {
                    Ok(node) => {
                        let idx = index.len();
                        index.insert(path.clone(), idx);
                        unresolved.push_back((path, node));
                    }
                    Err(err) => {
                        unresolved_imports.extend(importers.remove(&path).unwrap_or_default());
                        trace!("failed to read import {:?}: {:?}", path, err);
                    }
                }
            }
            edges.extend(pending_edges.into_iter().map(|imports| {
                imports.into_iter().filter_map(|path| index.get(&path).copied()).collect::<Vec<_>>()
            }));
        }

        // Build `rev_edges`
        for (idx, edges) in edges.iter().enumerate() {
            for &edge in edges {
                rev_edges[edge].push(idx);
            }
        }

        if !unresolved_imports.is_empty() {
            // notify on all unresolved imports
            crate::report::unresolved_imports(
                &unresolved_imports
                    .iter()
                    .map(|(i, f)| (i.as_path(), f.as_path()))
                    .collect::<Vec<_>>(),
                &paths.remappings,
            );
        }

        parser.finalize_imports(&mut nodes, &resolved_solc_include_paths)?;

        let edges = GraphEdges {
            edges,
            rev_edges,
            rev_indices: index.iter().map(|(k, v)| (*v, k.clone())).collect(),
            indices: index,
            num_input_files,
            input_jobs: Vec::new(),
            jobs: Vec::new(),
            versions: nodes
                .iter()
                .enumerate()
                .map(|(idx, node)| (idx, node.data.version_req().cloned()))
                .collect(),
            data: Default::default(),
            parser: Some(parser),
            unresolved_imports,
            resolved_solc_include_paths,
        };
        Ok(Self { nodes, edges, root: paths.root.clone() })
    }

    /// Resolves the dependencies of a project's source contracts
    pub fn resolve(
        paths: &ProjectPathsConfig<<P::ParsedSource as ParsedSource>::Language>,
    ) -> Result<Self> {
        Self::resolve_sources(paths, paths.read_input_files()?)
    }

    /// Consumes the nodes of the graph and returns all input files together with their appropriate
    /// version and the edges of the graph
    ///
    /// First we determine the compatible version for each input file (from sources and test folder,
    /// see `Self::resolve`) and then we add all resolved library imports.
    pub fn into_sources_by_version<C, T>(
        self,
        project: &Project<C, T>,
    ) -> Result<ResolvedSources<'_, C>>
    where
        T: ArtifactOutput<CompilerContract = C::CompilerContract>,
        C: Compiler<Parser = P, Language = <P::ParsedSource as ParsedSource>::Language>,
    {
        self.into_sources_with_versions(project, &HashMap::new())
    }

    /// Prefer compiler versions for this resolution, keyed by absolute input paths.
    ///
    /// A compatible preference narrows the input's candidates before grouping, so other inputs
    /// can share that compiler. It can select a downloadable version over an installed one.
    /// Offline mode only considers installed versions. Relative paths, dependency-only paths
    /// and incompatible preferences are ignored.
    ///
    /// If an input and its importer resolve to different jobs, both jobs include the input.
    pub fn into_sources_with_versions<'a, C, T>(
        self,
        project: &'a Project<C, T>,
        versions: &HashMap<PathBuf, Version>,
    ) -> Result<ResolvedSources<'a, C>>
    where
        T: ArtifactOutput<CompilerContract = C::CompilerContract>,
        C: Compiler<Parser = P, Language = <P::ParsedSource as ParsedSource>::Language>,
    {
        /// insert the imports of the given node into the sources map
        /// There can be following graph:
        /// `A(<=0.8.10) imports C(>0.4.0)` and `B(0.8.11) imports C(>0.4.0)`
        /// where `C` is a library import, in which case we assign `C` only to the first input file.
        /// However, it's not required to include them in the solc `CompilerInput` as they would get
        /// picked up by solc otherwise, but we add them, so we can create a corresponding
        /// cache entry for them as well. This can be optimized however
        fn insert_imports(
            idx: usize,
            nodes: &[(PathBuf, Source)],
            sources: &mut Sources,
            edges: &[Vec<usize>],
            processed_sources: &mut HashSet<usize>,
        ) {
            // iterate over all dependencies not processed yet
            for dep in edges[idx].iter().copied() {
                // keep track of processed dependencies, if the dep was already in the set we have
                // processed it already
                if !processed_sources.insert(dep) {
                    continue;
                }

                // library import
                if let Some((path, source)) = nodes.get(dep).cloned() {
                    sources.insert(path, source);
                    insert_imports(dep, nodes, sources, edges, processed_sources);
                }
            }
        }

        let versioned_nodes = self.get_input_node_versions(project, versions)?;
        let versioned_nodes = self.resolve_settings(project, versioned_nodes)?;
        let (nodes, mut edges) = self.split();
        edges.input_jobs.resize(edges.num_input_files, None);

        let mut resulted_sources = HashMap::new();
        let mut default_profiles = HashMap::new();

        let profiles = project.settings_profiles().collect::<Vec<_>>();

        // determine the `Sources` set for each solc version
        for (language, versioned_nodes) in versioned_nodes {
            let mut versioned_sources = Vec::with_capacity(versioned_nodes.len());

            for (version, profile_to_nodes) in versioned_nodes {
                for (profile_idx, input_node_indexes) in profile_to_nodes {
                    let profile = profiles[profile_idx];
                    let job = edges.jobs.len();
                    edges.jobs.push((version.clone(), profile.0.to_owned()));
                    let mut sources = Sources::new();

                    // all input nodes will be processed
                    let mut processed_sources = input_node_indexes.iter().copied().collect();

                    // we only process input nodes (from sources, tests for example)
                    for idx in input_node_indexes {
                        edges.input_jobs[idx] = Some(job);
                        let (path, source) = nodes[idx].clone();
                        default_profiles.insert(path.clone(), profile.0);
                        sources.insert(path, source);
                        insert_imports(
                            idx,
                            &nodes,
                            &mut sources,
                            &edges.edges,
                            &mut processed_sources,
                        );
                    }
                    versioned_sources.push((version.clone(), sources, profile));
                }
            }

            resulted_sources.insert(language, versioned_sources);
        }

        Ok(ResolvedSources { sources: resulted_sources, primary_profiles: default_profiles, edges })
    }

    /// Highlight the conflicting pair, or every file if no single pair explains the conflict.
    ///
    /// ```text
    /// path/to/a.sol (<version>) imports:
    ///     path/to/b.sol (<version>)
    ///     path/to/c.sol (<version>)
    ///     ...
    /// ```
    fn format_imports_list<
        C: Compiler,
        T: ArtifactOutput<CompilerContract = C::CompilerContract>,
        W: std::fmt::Write,
    >(
        &self,
        idx: usize,
        conflict: Option<[usize; 2]>,
        project: &Project<C, T>,
        f: &mut W,
    ) -> std::result::Result<(), std::fmt::Error> {
        let format_node = |idx, f: &mut W| {
            let node = self.node(idx);
            let color = if conflict.is_none_or(|pair| pair.contains(&idx)) {
                Color::Red
            } else {
                Color::White
            };

            let mut line = utils::source_name(&node.path, &self.root).display().to_string();
            if let Some(req) = self.version_requirement(idx, project) {
                line.push_str(&format!(" {req}"));
            }

            write!(f, "{}", line.paint(color))
        };
        format_node(idx, f)?;
        write!(f, " imports:")?;
        for dep in self.node_ids(idx).skip(1) {
            write!(f, "\n    ")?;
            format_node(dep, f)?;
        }

        Ok(())
    }

    /// Borrow a single requirement. Combine both sets of comparators before matching so
    /// either can admit a prerelease version.
    fn version_requirement<
        'a,
        C: Compiler,
        T: ArtifactOutput<CompilerContract = C::CompilerContract>,
    >(
        &'a self,
        idx: usize,
        project: &'a Project<C, T>,
    ) -> Option<Cow<'a, VersionReq>> {
        let node = self.node(idx);
        let parsed = node.data.version_req();
        let restricted = project.restrictions.get(&node.path).and_then(|r| r.version.as_ref());

        match (parsed, restricted) {
            (Some(a), Some(b)) => Some(Cow::Owned(VersionReq {
                comparators: [a.comparators.as_slice(), b.comparators.as_slice()].concat(),
            })),
            (Some(req), None) | (None, Some(req)) => Some(Cow::Borrowed(req)),
            (None, None) => None,
        }
    }

    /// Filter the input's available versions against the root and its imports.
    fn compatible_versions<
        'a,
        C: Compiler,
        T: ArtifactOutput<CompilerContract = C::CompilerContract>,
    >(
        &self,
        idx: usize,
        versions: &'a [CompilerVersion],
        project: &Project<C, T>,
    ) -> Result<Vec<&'a CompilerVersion>, String> {
        let mut candidates = versions.iter().collect::<Vec<_>>();
        for node in self.node_ids(idx) {
            if let Some(req) = self.version_requirement(node, project) {
                candidates.retain(|v| req.matches(v.as_ref()));
                if candidates.is_empty() {
                    return Err(self.version_conflict(idx, node, req, versions, project));
                }
            }
        }
        Ok(candidates)
    }

    /// Check the failing requirement in isolation using the same compiler and offline policy.
    #[cold]
    fn version_conflict<C: Compiler, T: ArtifactOutput<CompilerContract = C::CompilerContract>>(
        &self,
        idx: usize,
        failed: usize,
        req: Cow<'_, VersionReq>,
        versions: &[CompilerVersion],
        project: &Project<C, T>,
    ) -> String {
        let matching = versions.iter().filter(|v| req.matches(v.as_ref())).collect::<Vec<_>>();
        if matching.is_empty() {
            let err = if project.offline {
                SourceVersionError::NoMatchingVersionOffline(req.into_owned())
            } else {
                SourceVersionError::NoMatchingVersion(req.into_owned())
            };
            let f = utils::source_name(&self.node(failed).path, &self.root).display();
            return format!("Encountered invalid compiler version in {f}: {err}");
        }

        let conflict = self.node_ids(idx).find(|&node| {
            self.version_requirement(node, project)
                .is_some_and(|req| !matching.iter().any(|v| req.matches(v.as_ref())))
        });
        let mut msg = "Found incompatible versions:\n".white().to_string();
        self.format_imports_list(idx, conflict.map(|node| [node, failed]), project, &mut msg)
            .unwrap();
        msg
    }

    /// Select the first profile that satisfies the input and all its imports.
    fn resolve_profile<C: Compiler, T: ArtifactOutput<CompilerContract = C::CompilerContract>>(
        &self,
        idx: usize,
        project: &Project<C, T>,
    ) -> Result<usize, String> {
        let mut candidates = project.settings_profiles().enumerate().collect::<Vec<_>>();
        for node in self.node_ids(idx) {
            if let Some(req) = project.restrictions.get(&self.node(node).path) {
                candidates.retain(|(_, (_, settings))| settings.satisfies_restrictions(req));
                if candidates.is_empty() {
                    return Err(self.profile_conflict(idx, node, &req.restrictions, project));
                }
            }
        }
        Ok(candidates[0].0)
    }

    /// Distinguish a missing profile from conflicting restrictions on the input and its imports.
    #[cold]
    fn profile_conflict<C: Compiler, T: ArtifactOutput<CompilerContract = C::CompilerContract>>(
        &self,
        idx: usize,
        failed: usize,
        req: &<C::Settings as CompilerSettings>::Restrictions,
        project: &Project<C, T>,
    ) -> String {
        let matching = project
            .settings_profiles()
            .filter(|(_, settings)| settings.satisfies_restrictions(req))
            .collect::<Vec<_>>();
        if matching.is_empty() {
            let f = utils::source_name(&self.node(failed).path, &self.root).display();
            return format!("Missing profile satisfying settings restrictions for {f}");
        }

        let conflict = self.node_ids(idx).find(|&node| {
            project.restrictions.get(&self.node(node).path).is_some_and(|req| {
                !matching.iter().any(|(_, settings)| settings.satisfies_restrictions(req))
            })
        });
        let mut msg = "Found incompatible settings restrictions:\n".white().to_string();
        self.format_imports_list(idx, conflict.map(|node| [node, failed]), project, &mut msg)
            .unwrap();
        msg
    }

    fn input_nodes_by_language(&self) -> HashMap<L<P>, Vec<usize>> {
        let mut nodes = HashMap::new();

        for (idx, node) in self.input_nodes().enumerate() {
            nodes.entry(node.data.language()).or_insert_with(Vec::new).push(idx);
        }

        nodes
    }

    /// Returns a map of versions together with the input nodes that are compatible with that
    /// version.
    ///
    /// This will essentially do a DFS on all input sources and their transitive imports and
    /// checking that all can compiled with the version stated in the input file.
    ///
    /// Returns an error message with __all__ input files that don't have compatible imports.
    ///
    /// This also attempts to prefer local installations over remote available.
    /// If `offline` is set to `true` then only already installed.
    #[allow(clippy::type_complexity)]
    fn get_input_node_versions<
        C: Compiler<Language = L<P>>,
        T: ArtifactOutput<CompilerContract = C::CompilerContract>,
    >(
        &self,
        project: &Project<C, T>,
        input_versions: &HashMap<PathBuf, Version>,
    ) -> Result<HashMap<L<P>, HashMap<Version, Vec<usize>>>> {
        trace!("resolving input node versions");

        let mut resulted_nodes = HashMap::new();

        for (language, nodes) in self.input_nodes_by_language() {
            // this is likely called by an application and will be eventually printed so we don't
            // exit on first error, instead gather all the errors and return a bundled
            // error message instead
            let mut errors = Vec::new();

            // The fast path uses the compiler's version order.
            let mut all_versions = project.compiler.available_versions(&language);
            let downloadable = all_versions.iter().any(|v| !v.is_installed());
            if project.offline {
                all_versions.retain(|v| v.is_installed());
            }

            // A file restricted to another compiler takes its versions, while its imports build
            // with whichever compiler builds the file.
            let restricted_compiler =
                |idx: usize| project.restrictions.get(&self.node(idx).path)?.compiler.as_ref();
            if all_versions.is_empty()
                && nodes.iter().any(|idx| restricted_compiler(*idx).is_none())
            {
                let reason = if downloadable {
                    "no compiler is installed and offline mode prevents downloading one. \
                     Build once without offline mode, or configure the path to a local compiler."
                } else {
                    "no usable compiler was found. Check that a compatible compiler is installed \
                     and runs, or configure its executable path."
                };
                return Err(SolcError::msg(format!("Found {language} sources, but {reason}")));
            }

            let mut inputs = Vec::with_capacity(nodes.len());
            let restricted_versions = nodes
                .iter()
                .filter_map(|idx| restricted_compiler(*idx))
                .map(|build| {
                    let mut versions = project.compiler.restricted_versions(&language, build);
                    if project.offline {
                        versions.retain(|v| v.is_installed());
                    }
                    (build, versions)
                })
                .collect::<HashMap<_, _>>();
            // walking through the node's dep tree and filtering the versions along the way
            for idx in nodes {
                let versions = restricted_compiler(idx)
                    .map_or(&all_versions, |build| &restricted_versions[build]);
                if versions.is_empty() {
                    let f = utils::source_name(&self.node(idx).path, &self.root).display();
                    errors.push(format!("{f}: no version of its restricted compiler is available"));
                    continue;
                }
                let mut candidates = match self.compatible_versions(idx, versions, project) {
                    Ok(candidates) => candidates,
                    Err(err) => {
                        errors.push(err);
                        continue;
                    }
                };

                // Let compatible inputs share the preferred compiler during version resolution.
                if !input_versions.is_empty()
                    && let Some(version) = input_versions.get(self.node(idx).path())
                    && let Some(pos) = candidates.iter().position(|v| v.as_ref() == version)
                {
                    candidates.swap(0, pos);
                    candidates.truncate(1);
                }

                inputs.push(InputCandidates { idx, versions: candidates.into_boxed_slice() });
            }

            if !errors.is_empty() {
                let message = errors.join("\n");
                debug!("failed to resolve versions: {message}");
                return Err(SolcError::msg(message));
            }

            let versioned_nodes = InputCandidates::group(inputs);
            trace!("resolved {} versions {:?}", versioned_nodes.len(), versioned_nodes.keys());
            resulted_nodes.insert(language, versioned_nodes);
        }

        Ok(resulted_nodes)
    }

    #[allow(clippy::complexity)]
    fn resolve_settings<
        C: Compiler<Language = L<P>>,
        T: ArtifactOutput<CompilerContract = C::CompilerContract>,
    >(
        &self,
        project: &Project<C, T>,
        input_nodes_versions: HashMap<L<P>, HashMap<Version, Vec<usize>>>,
    ) -> Result<HashMap<L<P>, HashMap<Version, HashMap<usize, Vec<usize>>>>> {
        let mut resulted_sources = HashMap::new();
        let mut errors = Vec::new();
        for (language, versions) in input_nodes_versions {
            let mut versioned_sources = HashMap::new();
            for (version, nodes) in versions {
                // Without restrictions every input keeps the first (default) profile.
                if project.restrictions.is_empty() {
                    versioned_sources.insert(version, HashMap::from([(0, nodes)]));
                    continue;
                }

                let mut profile_to_nodes = HashMap::<_, Vec<_>>::new();
                for idx in nodes {
                    match self.resolve_profile(idx, project) {
                        Ok(profile) => profile_to_nodes.entry(profile).or_default().push(idx),
                        Err(err) => errors.push(err),
                    }
                }
                versioned_sources.insert(version, profile_to_nodes);
            }
            resulted_sources.insert(language, versioned_sources);
        }

        if errors.is_empty() {
            Ok(resulted_sources)
        } else {
            let s = errors.join("\n");
            debug!("failed to resolve settings: {s}");
            Err(SolcError::msg(s))
        }
    }
}

/// Compatible versions for one root, initially in the order supplied by its compiler.
struct InputCandidates<'a> {
    idx: usize,
    versions: Box<[&'a CompilerVersion]>,
}

impl<'a> InputCandidates<'a> {
    fn best(&self) -> &'a CompilerVersion {
        self.versions
            .iter()
            .copied()
            .rfind(|v| v.is_installed())
            .unwrap_or_else(|| self.versions.last().expect("compatible input"))
    }

    /// Returns a compiler version shared by all inputs, if any.
    ///
    /// If inputs disagree on the best version, this sorts each list in [`CompilerVersion`]
    /// order (installed before remote) for binary search. If no version is shared,
    /// [`Self::group`] uses the sorted lists to check which jobs each input can reuse.
    fn common_or_sort_for_reuse(inputs: &mut [Self]) -> Option<&'a CompilerVersion> {
        let first = inputs.first()?.best();
        if inputs.iter().skip(1).all(|input| input.best() == first) {
            return Some(first);
        }

        for input in &mut *inputs {
            input.versions.sort_unstable();
        }

        // Try the shortest list, installed versions first. Stop at the first common version.
        let shortest = inputs.iter().min_by_key(|input| input.versions.len())?;
        let descending = shortest.versions.iter().rev().copied();
        descending
            .clone()
            .filter(|v| v.is_installed())
            .chain(descending.filter(|v| !v.is_installed()))
            .find(|v| inputs.iter().all(|input| input.versions.binary_search(v).is_ok()))
    }

    fn group(mut inputs: Vec<Self>) -> HashMap<Version, Vec<usize>> {
        if let Some(version) = Self::common_or_sort_for_reuse(&mut inputs) {
            let nodes = inputs.into_iter().map(|input| input.idx).collect();
            return HashMap::from([(version.as_ref().clone(), nodes)]);
        }

        // Plan required downloads first so installing them doesn't change which local jobs we need.
        inputs.sort_unstable_by_key(|input| {
            let best = input.best();
            (best.is_installed(), best.as_ref())
        });
        let mut jobs = Vec::new();
        for input in &inputs {
            if !jobs.iter().any(|v| input.versions.binary_search(v).is_ok()) {
                jobs.push(input.best());
            }
        }

        // Compare version numbers directly because CompilerVersion sorts remote versions last.
        let mut groups = HashMap::<_, Vec<_>>::new();
        for input in inputs {
            let version = jobs
                .iter()
                .copied()
                .filter(|v| input.versions.binary_search(v).is_ok())
                .max_by_key(|&v| v.as_ref())
                .unwrap_or_else(|| input.best());
            groups.entry(version).or_default().push(input.idx);
        }
        groups.into_iter().map(|(version, nodes)| (version.as_ref().clone(), nodes)).collect()
    }
}

/// An iterator over a node and its dependencies
///
/// Yields the first node, then each of its dependencies once. A node in an import cycle depends on
/// itself, so the first node can come twice.
#[derive(Debug)]
pub struct NodesIter<'a, P: SourceParser> {
    /// stack of nodes
    stack: VecDeque<usize>,
    visited: Vec<bool>,
    graph: &'a GraphEdges<P>,
}

impl<'a, P: SourceParser> NodesIter<'a, P> {
    fn new(start: usize, graph: &'a GraphEdges<P>) -> Self {
        Self { stack: VecDeque::from([start]), visited: vec![false; graph.edges.len()], graph }
    }
}

impl<P: SourceParser> Iterator for NodesIter<'_, P> {
    type Item = usize;
    fn next(&mut self) -> Option<Self::Item> {
        let node = self.stack.pop_front()?;

        // Push the direct dependencies that were not visited yet.
        for &import in self.graph.imported_nodes(node) {
            if !mem::replace(&mut self.visited[import], true) {
                self.stack.push_back(import);
            }
        }
        Some(node)
    }
}

#[derive(Clone, Debug)]
pub struct Node<S> {
    /// path of the solidity  file
    path: PathBuf,
    /// content of the solidity file
    source: Source,
    /// parsed data
    pub data: S,
}

impl<S> Node<S> {
    pub const fn new(path: PathBuf, source: Source, data: S) -> Self {
        Self { path, source, data }
    }

    pub fn map_data<T>(self, f: impl FnOnce(S) -> T) -> Node<T> {
        Node::new(self.path, self.source, f(self.data))
    }
}

impl<S: ParsedSource> Node<S> {
    /// Reads the content of the file and returns a [Node] containing relevant information
    pub fn read(file: &Path) -> Result<Self> {
        let source = Source::read_(file)?;
        Self::parse(file, source)
    }

    pub fn parse(file: &Path, source: Source) -> Result<Self> {
        let data = S::parse(source.as_ref(), file)?;
        Ok(Self::new(file.to_path_buf(), source, data))
    }

    /// Returns the path of the file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the contents of the file.
    pub fn content(&self) -> &str {
        &self.source.content
    }

    pub fn unpack(&self) -> (&Path, &Source) {
        (&self.path, &self.source)
    }
}

/// Helper type for formatting a node
pub(crate) struct DisplayNode<'a, S> {
    node: &'a Node<S>,
    root: &'a PathBuf,
}

impl<S: ParsedSource> fmt::Display for DisplayNode<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = utils::source_name(&self.node.path, self.root);
        write!(f, "{}", path.display())?;
        if let Some(v) = self.node.data.version_req() {
            write!(f, " {v}")?;
        }
        Ok(())
    }
}

/// Errors thrown when checking the compiler version of a file.
///
/// These messages intentionally use the generic word "compiler" rather than naming a specific
/// language, because the resolver is reused for every [`Compiler`] (Solidity, Vyper, …).
#[derive(Debug, thiserror::Error)]
enum SourceVersionError {
    #[error("No compiler version exists that matches the version requirement: {0}")]
    NoMatchingVersion(VersionReq),
    #[error("No compiler version installed that matches the version requirement: {0}")]
    NoMatchingVersionOffline(VersionReq),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ProjectBuilder,
        compilers::{
            CompilerOutput,
            multi::{MultiCompiler, MultiCompilerParser},
        },
    };

    /// A compiler that only reports the given versions.
    #[derive(Clone)]
    struct VersionsOnly(Vec<CompilerVersion>);

    impl Compiler for VersionsOnly {
        type Input = <MultiCompiler as Compiler>::Input;
        type CompilationError = <MultiCompiler as Compiler>::CompilationError;
        type CompilerContract = <MultiCompiler as Compiler>::CompilerContract;
        type Parser = MultiCompilerParser;
        type Settings = <MultiCompiler as Compiler>::Settings;
        type Language = <MultiCompiler as Compiler>::Language;

        fn compile(
            &self,
            _input: &Self::Input,
        ) -> Result<CompilerOutput<Self::CompilationError, Self::CompilerContract>> {
            unreachable!("version resolution does not compile")
        }

        fn available_versions(&self, _language: &Self::Language) -> Vec<CompilerVersion> {
            self.0.clone()
        }
    }

    fn missing_compiler_error(file: &str, versions: Vec<CompilerVersion>, offline: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        std::fs::create_dir_all(&paths.sources).unwrap();
        std::fs::write(paths.sources.join(file), "").unwrap();
        let mut project = ProjectBuilder::<VersionsOnly>::new(Default::default())
            .paths(paths)
            .build(VersionsOnly(versions))
            .unwrap();
        project.offline = offline;
        let graph = Graph::<MultiCompilerParser>::resolve(&project.paths).unwrap();
        graph.get_input_node_versions(&project, &HashMap::new()).unwrap_err().to_string()
    }

    #[test]
    fn missing_compiler_error_blames_offline_mode_only_for_downloadable_compilers() {
        // Vyper is never downloaded, so offline mode makes no difference.
        for offline in [false, true] {
            let err = missing_compiler_error("Example.vy", vec![], offline);
            assert!(err.contains("Found Vyper sources, but no usable compiler was found"), "{err}");
            assert!(!err.contains("offline"), "{err}");
        }

        let remote = vec![CompilerVersion::Remote(Version::new(0, 8, 30))];
        let err = missing_compiler_error("Example.sol", remote, true);
        assert!(err.contains("Found Solidity sources, but no compiler is installed"), "{err}");
        assert!(err.contains("Build once without offline mode"), "{err}");
    }

    #[test]
    fn input_versions_share_a_job_with_compatible_imports() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        let root = paths.sources.join("Root.sol");
        let lib = paths.sources.join("Lib.sol");
        std::fs::create_dir_all(&paths.sources).unwrap();
        std::fs::write(&root, r#"pragma solidity ^0.8.0; import "./Lib.sol";"#).unwrap();
        std::fs::write(&lib, "pragma solidity ^0.8.0;").unwrap();
        let old = Version::new(0, 8, 20);
        let compiler = VersionsOnly(vec![
            CompilerVersion::Installed(old.clone()),
            CompilerVersion::Installed(Version::new(0, 8, 25)),
        ]);
        let project =
            ProjectBuilder::<VersionsOnly>::default().paths(paths).build(compiler).unwrap();
        let graph = Graph::<MultiCompilerParser>::resolve(&project.paths).unwrap();
        let versions = HashMap::from([(root.clone(), old.clone())]);
        let resolved = graph.into_sources_with_versions(&project, &versions).unwrap();

        let mut jobs = resolved.sources.into_values().flatten();
        let (version, sources, _) = jobs.next().unwrap();
        assert_eq!(version, old);
        assert!(sources.contains_key(&root));
        assert!(sources.contains_key(&lib));
        assert!(jobs.next().is_none());
    }

    #[test]
    fn input_versions_are_scoped_to_one_resolution_and_its_roots() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        std::fs::create_dir_all(&paths.sources).unwrap();
        let flexible = paths.sources.join("Flexible.sol");
        let pinned = paths.sources.join("Pinned.sol");
        let other = paths.sources.join("Other.sol");
        std::fs::write(&flexible, "pragma solidity ^0.8.0;").unwrap();
        std::fs::write(&pinned, r#"pragma solidity =0.8.20; import "./Flexible.sol";"#).unwrap();
        std::fs::write(&other, "pragma solidity ^0.8.0;").unwrap();

        let old = Version::new(0, 8, 20);
        let new = Version::new(0, 8, 25);
        let compiler = VersionsOnly(vec![
            CompilerVersion::Installed(old.clone()),
            CompilerVersion::Installed(new.clone()),
        ]);
        let project =
            ProjectBuilder::<VersionsOnly>::default().paths(paths).build(compiler).unwrap();
        let graph = || Graph::<MultiCompilerParser>::resolve(&project.paths).unwrap();
        let versions =
            HashMap::from([(flexible.clone(), new.clone()), (pinned.clone(), new.clone())]);
        let ResolvedSources { sources, edges, .. } =
            graph().into_sources_with_versions(&project, &versions).unwrap();
        // Flexible prefers 0.8.25 as a root, but its importer Pinned requires 0.8.20.
        let jobs = sources
            .into_values()
            .flatten()
            .map(|(version, sources, _)| (version, sources))
            .collect::<HashMap<_, _>>();
        assert!(jobs[&old].contains_key(&flexible));
        assert!(jobs[&new].contains_key(&flexible));
        assert_eq!(edges.input_job(edges.node_id(&flexible)), Some((&new, "default")));
        assert_eq!(edges.input_job(edges.node_id(&pinned)), Some((&old, "default")));
        assert_eq!(edges.input_job(edges.node_id(&other)), Some((&new, "default")));

        let edges = graph().into_sources_by_version(&project).unwrap().edges;
        assert_eq!(edges.input_job(edges.node_id(&flexible)), Some((&old, "default")));
    }

    #[test]
    fn input_versions_prefer_the_highest_compatible_job() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        let [a, b, c, d] =
            ["A.sol", "B.sol", "C.sol", "D.sol"].map(|file| paths.sources.join(file));
        let sources = Sources::from([
            (a.clone(), Source::new("pragma solidity <=0.8.25;")),
            (b.clone(), Source::new("pragma solidity ^0.8.0;")),
            (c.clone(), Source::new("pragma solidity =0.8.30;")),
            (d.clone(), Source::new("pragma solidity <=0.8.25;")),
        ]);
        let [old, middle, latest] = [20, 25, 30].map(|patch| Version::new(0, 8, patch));
        let compiler = VersionsOnly(vec![
            CompilerVersion::Installed(latest.clone()),
            CompilerVersion::Installed(old.clone()),
            CompilerVersion::Installed(middle),
        ]);
        let project =
            ProjectBuilder::<VersionsOnly>::default().paths(paths).build(compiler).unwrap();
        let graph = Graph::<MultiCompilerParser>::resolve_sources(&project.paths, sources).unwrap();
        let versions = HashMap::from([(a.clone(), old.clone())]);
        let edges = graph.into_sources_with_versions(&project, &versions).unwrap().edges;

        // Only D needs to reuse A's preferred version. B can also use C's newer job.
        assert_eq!(edges.input_job(edges.node_id(&a)), Some((&old, "default")));
        assert_eq!(edges.input_job(edges.node_id(&b)), Some((&latest, "default")));
        assert_eq!(edges.input_job(edges.node_id(&c)), Some((&latest, "default")));
        assert_eq!(edges.input_job(edges.node_id(&d)), Some((&old, "default")));
    }

    #[test]
    fn input_versions_are_independent_of_file_names() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        let [b, c, d] = ["B.sol", "C.sol", "D.sol"].map(|file| paths.sources.join(file));
        let [old, middle, latest] = [20, 25, 30].map(|patch| Version::new(0, 8, patch));
        let compiler = VersionsOnly(vec![
            CompilerVersion::Installed(Version::new(0, 8, 18)),
            CompilerVersion::Installed(Version::new(0, 8, 19)),
            CompilerVersion::Installed(old.clone()),
            CompilerVersion::Installed(middle.clone()),
            CompilerVersion::Installed(Version::new(0, 8, 26)),
            CompilerVersion::Installed(latest.clone()),
        ]);
        let project = ProjectBuilder::<VersionsOnly>::default()
            .paths(paths)
            .offline()
            .build(compiler)
            .unwrap();

        for (pragma, expected) in
            [("=0.8.20", &old), (">=0.8.18 <=0.8.20", &old), (">=0.8.25 <0.8.30", &middle)]
        {
            for name in ["A.sol", "Z.sol"] {
                let renamed = project.paths.sources.join(name);
                let sources = Sources::from([
                    (renamed.clone(), Source::new(format!("pragma solidity {pragma};"))),
                    (b.clone(), Source::new("pragma solidity ^0.8.0;")),
                    (c.clone(), Source::new("pragma solidity =0.8.30;")),
                    (d.clone(), Source::new("pragma solidity >=0.8.20 <=0.8.25;")),
                ]);
                let graph =
                    Graph::<MultiCompilerParser>::resolve_sources(&project.paths, sources).unwrap();
                let edges = graph.into_sources_by_version(&project).unwrap().edges;
                assert_eq!(edges.input_job(edges.node_id(&b)), Some((&latest, "default")));
                assert_eq!(edges.input_job(edges.node_id(&d)), Some((expected, "default")));
                assert_eq!(edges.input_job(edges.node_id(&renamed)), Some((expected, "default")));
            }
        }
    }

    #[test]
    fn input_versions_are_stable_after_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        let [a, b, c, d, e] =
            ["A.sol", "B.sol", "C.sol", "D.sol", "E.sol"].map(|file| paths.sources.join(file));
        let sources = Sources::from([
            (a.clone(), Source::new("pragma solidity ^0.8.0;")),
            (b.clone(), Source::new("pragma solidity =0.8.20;")),
            (c.clone(), Source::new("pragma solidity =0.8.30;")),
            (d.clone(), Source::new("pragma solidity >=0.8.20 <=0.8.25;")),
            (e.clone(), Source::new("pragma solidity >=0.8.25 <=0.8.30;")),
        ]);
        let [old, middle, latest] = [20, 25, 30].map(|patch| Version::new(0, 8, patch));
        let installed = CompilerVersion::Installed;
        let remote = CompilerVersion::Remote;

        // B and C pin 0.8.20 and 0.8.30. If E starts a 0.8.25 job before C's download,
        // D switches from 0.8.25 to 0.8.20 on the next build.
        for (lower, higher) in [
            (remote(old.clone()), installed(latest.clone())),
            (installed(old.clone()), remote(latest.clone())),
            (remote(old.clone()), remote(latest.clone())),
            (installed(old.clone()), installed(latest.clone())),
        ] {
            let compiler = VersionsOnly(vec![lower, installed(middle.clone()), higher]);
            let project = ProjectBuilder::<VersionsOnly>::default()
                .paths(paths.clone())
                .build(compiler)
                .unwrap();
            let graph =
                Graph::<MultiCompilerParser>::resolve_sources(&project.paths, sources.clone())
                    .unwrap();
            let edges = graph.into_sources_by_version(&project).unwrap().edges;
            assert_eq!(edges.input_job(edges.node_id(&a)), Some((&latest, "default")));
            assert_eq!(edges.input_job(edges.node_id(&b)), Some((&old, "default")));
            assert_eq!(edges.input_job(edges.node_id(&c)), Some((&latest, "default")));
            assert_eq!(edges.input_job(edges.node_id(&d)), Some((&old, "default")));
            assert_eq!(edges.input_job(edges.node_id(&e)), Some((&latest, "default")));
        }
    }

    #[test]
    fn input_versions_respect_installed_and_offline_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        let a = paths.sources.join("A.sol");
        let b = paths.sources.join("B.sol");
        let sources = Sources::from([
            (a.clone(), Source::new("pragma solidity ^0.8.0;")),
            (b.clone(), Source::new("pragma solidity ^0.8.0;")),
        ]);
        let old = Version::new(0, 8, 20);
        let remote = Version::new(0, 8, 25);
        let compiler = VersionsOnly(vec![
            CompilerVersion::Remote(remote.clone()),
            CompilerVersion::Installed(Version::new(0, 8, 30)),
            CompilerVersion::Installed(old.clone()),
        ]);
        let mut project =
            ProjectBuilder::<VersionsOnly>::default().paths(paths).build(compiler).unwrap();
        let versions = HashMap::from([(b.clone(), remote.clone())]);

        // Online, finding B's preference in A's list requires sorting before binary search.
        // Offline, both inputs agree on the last installed entry. This captures the current
        // fast path's sensitivity to compiler order, even when a newer version is installed.
        for (offline, expected) in [(false, &remote), (true, &old)] {
            project.offline = offline;
            let graph =
                Graph::<MultiCompilerParser>::resolve_sources(&project.paths, sources.clone())
                    .unwrap();
            let edges = graph.into_sources_with_versions(&project, &versions).unwrap().edges;
            assert_eq!(edges.input_job(edges.node_id(&a)), Some((expected, "default")));
            assert_eq!(edges.input_job(edges.node_id(&b)), Some((expected, "default")));
        }
    }

    #[test]
    fn profiles_follow_restrictions_on_imports() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        let root = paths.sources.join("Root.sol");
        let bridge = paths.sources.join("Bridge.sol");
        let lib = paths.sources.join("Lib.sol");
        std::fs::create_dir_all(&paths.sources).unwrap();
        std::fs::write(&lib, "pragma solidity ^0.8.0;").unwrap();
        std::fs::write(&bridge, r#"import "./Lib.sol";"#).unwrap();
        let sources = Sources::from([(
            root.clone(),
            Source::new(r#"pragma solidity ^0.8.0; import "./Bridge.sol"; import "./Lib.sol";"#),
        )]);
        let version = Version::new(0, 8, 25);
        let compiler = VersionsOnly(vec![CompilerVersion::Installed(version.clone())]);
        let mut project =
            ProjectBuilder::<VersionsOnly>::default().paths(paths).build(compiler).unwrap();
        let mut via_ir = project.settings.clone();
        via_ir.solc.via_ir = Some(true);
        project.additional_settings.insert("via_ir".into(), via_ir);
        let graph = || {
            Graph::<MultiCompilerParser>::resolve_sources(&project.paths, sources.clone()).unwrap()
        };

        let edges = graph().into_sources_by_version(&project).unwrap().edges;
        assert_eq!(edges.input_job(edges.node_id(&root)), Some((&version, "default")));

        project.restrictions.entry(lib).or_default().restrictions.solc.via_ir = Some(true);
        let edges = graph().into_sources_by_version(&project).unwrap().edges;
        assert_eq!(edges.input_job(edges.node_id(&root)), Some((&version, "via_ir")));

        project.restrictions.entry(bridge).or_default().restrictions.solc.via_ir = Some(false);
        let err = graph().into_sources_by_version(&project).err().unwrap();
        snapbox::assert_data_eq!(
            err.to_string(),
            snapbox::str![[r#"
[37mFound incompatible settings restrictions:
[0m[37msrc/Root.sol ^0.8.0[0m imports:
    [31msrc/Bridge.sol[0m
    [31msrc/Lib.sol ^0.8.0[0m
"#]]
        );

        project.additional_settings.remove("via_ir").unwrap();
        let err = graph().into_sources_by_version(&project).err().unwrap();
        snapbox::assert_data_eq!(
            err.to_string(),
            snapbox::str!["Missing profile satisfying settings restrictions for src/Lib.sol"]
        );
    }

    #[test]
    fn unavailable_versions_report_all_inputs_offline() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        let sources = Sources::from([
            (paths.sources.join("A.sol"), Source::new("pragma solidity =0.8.20;")),
            (paths.sources.join("B.sol"), Source::new("pragma solidity =0.8.30;")),
        ]);
        let compiler = VersionsOnly(vec![
            CompilerVersion::Installed(Version::new(0, 8, 25)),
            CompilerVersion::Remote(Version::new(0, 8, 30)),
        ]);
        let mut project =
            ProjectBuilder::<VersionsOnly>::default().paths(paths).build(compiler).unwrap();
        project.offline = true;
        let graph = Graph::<MultiCompilerParser>::resolve_sources(&project.paths, sources).unwrap();
        let err = graph.get_input_node_versions(&project, &HashMap::new()).unwrap_err();

        snapbox::assert_data_eq!(
            err.to_string(),
            snapbox::str![[r#"
Encountered invalid compiler version in src/A.sol: No compiler version installed that matches the version requirement: =0.8.20
Encountered invalid compiler version in src/B.sol: No compiler version installed that matches the version requirement: =0.8.30"#]]
        );
    }

    #[test]
    fn combined_requirements_preserve_prerelease_matching_and_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        let root = paths.sources.join("Root.sol");
        let sources = Sources::from([(root.clone(), Source::new("pragma solidity >=0.8.0;"))]);
        let version = Version::parse("0.8.25-rc.1").unwrap();
        let compiler = VersionsOnly(vec![CompilerVersion::Installed(version)]);
        let mut project =
            ProjectBuilder::<VersionsOnly>::default().paths(paths).build(compiler).unwrap();
        let graph = Graph::<MultiCompilerParser>::resolve_sources(&project.paths, sources).unwrap();

        // The pragma alone does not opt in to prereleases, but the combined requirement does.
        project.restrictions.entry(root.clone()).or_default().version =
            Some("=0.8.25-rc.1".parse().unwrap());
        graph.get_input_node_versions(&project, &HashMap::new()).unwrap();

        project.restrictions.entry(root).or_default().version = Some("=0.8.25".parse().unwrap());
        let err = graph.get_input_node_versions(&project, &HashMap::new()).unwrap_err();
        snapbox::assert_data_eq!(
            err.to_string(),
            snapbox::str![
                "Encountered invalid compiler version in src/Root.sol: No compiler version exists that matches the version requirement: >=0.8.0, =0.8.25"
            ]
        );
    }

    #[test]
    fn batched_imports_preserve_order_cycles_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::dapptools(dir.path()).unwrap();
        std::fs::create_dir_all(&paths.sources).unwrap();
        std::fs::create_dir_all(paths.root.join("lib")).unwrap();
        let root = paths.sources.join("Root.sol");
        let z = paths.root.join("lib/Z.sol");
        let a = paths.root.join("lib/A.sol");
        let shared = paths.root.join("lib/Shared.sol");
        std::fs::write(&root, r#"import "../lib/Z.sol"; import "../lib/A.sol"; import "../lib/Z.sol"; import "../lib/Missing.sol";"#).unwrap();
        std::fs::write(&z, r#"import "./Shared.sol";"#).unwrap();
        std::fs::write(&a, r#"import "./Shared.sol";"#).unwrap();
        std::fs::write(&shared, r#"import "./Z.sol";"#).unwrap();
        let graph = Graph::<SolParser>::resolve(&paths).unwrap();
        assert_eq!(
            graph.files(),
            &HashMap::from([(root.clone(), 0), (z.clone(), 1), (a, 2), (shared, 3)])
        );
        assert_eq!(graph.edges.edges, vec![vec![1, 2, 1], vec![3], vec![3], vec![1]]);
        assert_eq!(
            graph.edges.unresolved_imports,
            HashSet::from([(PathBuf::from("../lib/Missing.sol"), root)])
        );

        // A parse of one input file must not tie the session's thread pool to this thread.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            graph.parser().compiler().enter(|_| ());
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("session is unusable from another thread");

        let mut parser = <SolParser as SourceParser>::new(paths.with_language_ref());
        let missing = paths.root.join("Missing.sol");
        let results = parser.read_all(&[z.clone(), missing, z]);
        assert!(results[0].is_ok());
        assert!(results[1].is_err());
        assert!(results[2].is_ok());
        assert_eq!(results[0].as_ref().unwrap().content(), results[2].as_ref().unwrap().content());
    }

    #[test]
    fn can_resolve_hardhat_dependency_graph() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/hardhat-sample");
        let paths = ProjectPathsConfig::hardhat(&root).unwrap();

        let graph = Graph::<SolParser>::resolve(&paths).unwrap();

        assert_eq!(graph.edges.num_input_files, 1);
        assert_eq!(graph.files().len(), 2);

        assert_eq!(
            graph.files().clone(),
            HashMap::from([
                (paths.sources.join("Greeter.sol"), 0),
                (paths.root.join("node_modules/hardhat/console.sol"), 1),
            ])
        );
    }

    #[test]
    fn can_resolve_dapp_dependency_graph() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/dapp-sample");
        let paths = ProjectPathsConfig::dapptools(&root).unwrap();

        let graph = Graph::<SolParser>::resolve(&paths).unwrap();

        assert_eq!(graph.edges.num_input_files, 2);
        assert_eq!(graph.files().len(), 3);
        assert_eq!(
            graph.files().clone(),
            HashMap::from([
                (paths.sources.join("Dapp.sol"), 0),
                (paths.sources.join("Dapp.t.sol"), 1),
                (paths.root.join("lib/ds-test/src/test.sol"), 2),
            ])
        );

        let dapp_test = graph.node(1);
        assert_eq!(dapp_test.path, paths.sources.join("Dapp.t.sol"));
        assert_eq!(
            dapp_test.data.imports.iter().map(|i| i.data().path()).collect::<Vec<&Path>>(),
            vec![Path::new("ds-test/test.sol"), Path::new("./Dapp.sol")]
        );
        assert_eq!(graph.imported_nodes(1).to_vec(), vec![2, 0]);
    }

    #[test]
    fn can_print_dapp_sample_graph() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/dapp-sample");
        let paths = ProjectPathsConfig::dapptools(&root).unwrap();
        let graph = Graph::<SolParser>::resolve(&paths).unwrap();
        let mut out = Vec::<u8>::new();
        tree::print(&graph, &Default::default(), &mut out).unwrap();

        if !cfg!(windows) {
            assert_eq!(
                "
src/Dapp.sol >=0.6.6
src/Dapp.t.sol >=0.6.6
├── lib/ds-test/src/test.sol >=0.4.23
└── src/Dapp.sol >=0.6.6
"
                .trim_start()
                .as_bytes()
                .to_vec(),
                out
            );
        }

        graph.edges.parser().compiler.enter(|c| {
            assert_eq!(c.gcx().sources.len(), 3);
        });
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn can_print_hardhat_sample_graph() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/hardhat-sample");
        let paths = ProjectPathsConfig::hardhat(&root).unwrap();
        let graph = Graph::<SolParser>::resolve(&paths).unwrap();
        let mut out = Vec::<u8>::new();
        tree::print(&graph, &Default::default(), &mut out).unwrap();
        assert_eq!(
            "contracts/Greeter.sol >=0.6.0
└── node_modules/hardhat/console.sol >=0.4.22, <0.9.0
",
            String::from_utf8(out).unwrap()
        );
    }

    #[test]
    #[cfg(feature = "svm-solc")]
    fn test_print_unresolved() {
        use crate::{ProjectBuilder, solc::SolcCompiler};

        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-data/incompatible-pragmas");
        let paths = ProjectPathsConfig::dapptools(&root).unwrap();
        let graph = Graph::<SolParser>::resolve(&paths).unwrap();
        let Err(SolcError::Message(err)) = graph.get_input_node_versions(
            &ProjectBuilder::<SolcCompiler>::default()
                .paths(paths)
                .build(SolcCompiler::AutoDetect)
                .unwrap(),
            &HashMap::new(),
        ) else {
            panic!("expected error");
        };

        snapbox::assert_data_eq!(
            err,
            snapbox::str![[r#"
[37mFound incompatible versions:
[0m[31msrc/A.sol =0.8.25[0m imports:
    [37msrc/B.sol[0m
    [31msrc/C.sol =0.7.0[0m
"#]]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn can_read_different_case() {
        use crate::resolver::parse::SolData;
        use std::fs::{self, create_dir_all};
        use utils::tempdir;

        let tmp_dir = tempdir("out").unwrap();
        let path = tmp_dir.path().join("forge-std");
        create_dir_all(&path).unwrap();
        let existing = path.join("Test.sol");
        let non_existing = path.join("test.sol");
        fs::write(
            existing,
            "
pragma solidity ^0.8.10;
contract A {}
        ",
        )
        .unwrap();

        assert!(!non_existing.exists());

        let found = crate::resolver::Node::<SolData>::read(&non_existing).unwrap_err();
        matches!(found, SolcError::ResolveCaseSensitiveFileName { .. });
    }
}
