//! Workflow YAML parser, job-to-YAML matcher, and layered DAG layout engine.

use std::collections::{BTreeSet, HashMap, VecDeque};

use super::logs::timestamp_millis;
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::{Yaml, YamlEmitter, YamlLoader};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedWorkflow {
    pub name: Option<String>,
    pub triggers: Vec<String>,
    pub dispatch_inputs: Vec<DispatchInput>,
    pub has_workflow_dispatch: bool,
    pub jobs: Vec<YamlJobDef>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchInput {
    pub name: String,
    pub description: Option<String>,
    pub required: bool,
    pub default: Option<String>,
    pub kind: DispatchInputKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DispatchInputKind {
    String,
    Boolean,
    Number,
    Environment,
    Choice(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YamlJobDef {
    pub id: String,
    pub name: Option<String>,
    pub display_label: String,
    pub needs: Vec<String>,
    pub matrix: MatrixSpec,
    pub is_reusable_call: bool,
    pub has_expression_name: bool,
    pub order: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MatrixSpec {
    None,
    Static(Vec<Vec<(String, String)>>),
    Dynamic,
}

const MAX_YAML_BYTES: usize = 1 << 20;
const MAX_YAML_NODES: usize = 20_000;
const MAX_YAML_ALIASES: usize = 256;
const MAX_YAML_DEPTH: usize = 128;
const MAX_YAML_EXPANDED_SCALAR_BYTES: usize = 4 * MAX_YAML_BYTES;
const YAML_COMPLEXITY_ERROR: &str = "Workflow YAML exceeds complexity limit";

pub fn parse_workflow_yaml(yaml: &str) -> Result<ParsedWorkflow, String> {
    check_yaml_expansion(yaml)?;
    let documents = YamlLoader::load_from_str(yaml).map_err(|error| error.to_string())?;
    let [document] = documents.as_slice() else {
        return Err("Expected one workflow YAML document".into());
    };
    let mut nodes_left = MAX_YAML_NODES;
    check_yaml_nodes(document, &mut nodes_left)?;
    let root = document
        .as_hash()
        .ok_or("Expected a workflow YAML mapping")?;
    let events = root
        .get(&Yaml::String("on".into()))
        .or_else(|| root.get(&Yaml::Boolean(true)))
        .unwrap_or(&Yaml::BadValue);
    let triggers = match events {
        Yaml::Hash(events) => events.keys().filter_map(yaml_string).collect(),
        _ => string_list(events),
    };
    let dispatch_inputs = events["workflow_dispatch"]["inputs"]
        .as_hash()
        .into_iter()
        .flatten()
        .filter_map(|(name, input)| {
            Some(DispatchInput {
                name: yaml_string(name)?,
                description: yaml_string(&input["description"]),
                required: input["required"].as_bool().unwrap_or_default(),
                default: scalar_value(&input["default"]),
                kind: match input["type"].as_str() {
                    Some("boolean") => DispatchInputKind::Boolean,
                    Some("number") => DispatchInputKind::Number,
                    Some("environment") => DispatchInputKind::Environment,
                    Some("choice") => DispatchInputKind::Choice(
                        input["options"]
                            .as_vec()
                            .into_iter()
                            .flatten()
                            .filter_map(scalar_value)
                            .collect(),
                    ),
                    _ => DispatchInputKind::String,
                },
            })
        })
        .collect();
    let has_workflow_dispatch = triggers.iter().any(|event| event == "workflow_dispatch");
    let jobs = document["jobs"]
        .as_hash()
        .ok_or("Expected a workflow jobs mapping")?
        .iter()
        .enumerate()
        .map(|(order, (id, job))| {
            let id = yaml_string(id).ok_or("Expected a string job ID")?;
            if job.as_hash().is_none() {
                return Err(format!("Expected a mapping for job {id}"));
            }
            let name = yaml_string(&job["name"]);
            let has_expression_name = name.as_deref().is_some_and(has_expression);
            let display_label = name
                .as_ref()
                .filter(|_| !has_expression_name)
                .unwrap_or(&id)
                .clone();
            Ok(YamlJobDef {
                id,
                name,
                display_label,
                needs: string_list(&job["needs"]),
                matrix: parse_matrix(&job["strategy"]["matrix"]),
                is_reusable_call: job["uses"].as_str().is_some(),
                has_expression_name,
                order,
            })
        })
        .collect::<Result<_, _>>()?;

    Ok(ParsedWorkflow {
        name: yaml_string(&document["name"]),
        triggers,
        dispatch_inputs,
        has_workflow_dispatch,
        jobs,
    })
}

#[derive(Clone, Copy)]
struct YamlSize {
    nodes: usize,
    scalar_bytes: usize,
    depth: usize,
}

impl YamlSize {
    const LEAF: Self = Self {
        nodes: 1,
        scalar_bytes: 0,
        depth: 1,
    };

    fn add_child(&mut self, child: Self) {
        self.nodes += child.nodes;
        self.scalar_bytes += child.scalar_bytes;
        self.depth = self.depth.max(child.depth + 1);
    }
}

fn check_yaml_expansion(yaml: &str) -> Result<(), String> {
    if yaml.len() > MAX_YAML_BYTES {
        return Err(YAML_COMPLEXITY_ERROR.into());
    }

    // The loader clones both anchor definitions and alias references.
    let mut parser = Parser::new_from_str(yaml);
    let mut containers: Vec<(usize, YamlSize)> = Vec::new();
    let mut anchors = HashMap::new();
    let mut aliases_left = MAX_YAML_ALIASES;
    let mut nodes_left = MAX_YAML_NODES;
    let mut scalar_bytes_left = MAX_YAML_EXPANDED_SCALAR_BYTES;
    loop {
        let (event, _) = parser.next_token().map_err(|error| error.to_string())?;
        let (size, materialized, anchor) = match event {
            Event::StreamEnd => return Ok(()),
            Event::SequenceStart(anchor, _) | Event::MappingStart(anchor, _) => {
                if containers.len() == MAX_YAML_DEPTH {
                    return Err(YAML_COMPLEXITY_ERROR.into());
                }
                containers.push((anchor, YamlSize::LEAF));
                continue;
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let (anchor, size) = containers.pop().expect("parser pairs collection events");
                (size, YamlSize::LEAF, anchor)
            }
            Event::Scalar(text, _, anchor, _) => {
                let size = YamlSize {
                    scalar_bytes: text.len(),
                    ..YamlSize::LEAF
                };
                (size, size, anchor)
            }
            Event::Alias(id) => {
                aliases_left = aliases_left.checked_sub(1).ok_or(YAML_COMPLEXITY_ERROR)?;
                let size = anchors.get(&id).copied().unwrap_or(YamlSize::LEAF);
                (size, size, 0)
            }
            _ => continue,
        };
        if containers.len() + size.depth > MAX_YAML_DEPTH {
            return Err(YAML_COMPLEXITY_ERROR.into());
        }
        let (anchor_nodes, anchor_bytes) = if anchor == 0 {
            (0, 0)
        } else {
            anchors.insert(anchor, size);
            (size.nodes, size.scalar_bytes)
        };
        nodes_left = nodes_left
            .checked_sub(materialized.nodes + anchor_nodes)
            .ok_or(YAML_COMPLEXITY_ERROR)?;
        scalar_bytes_left = scalar_bytes_left
            .checked_sub(materialized.scalar_bytes + anchor_bytes)
            .ok_or(YAML_COMPLEXITY_ERROR)?;
        if let Some((_, parent)) = containers.last_mut() {
            parent.add_child(size);
        }
    }
}

fn check_yaml_nodes(value: &Yaml, nodes_left: &mut usize) -> Result<(), &'static str> {
    *nodes_left = nodes_left.checked_sub(1).ok_or(YAML_COMPLEXITY_ERROR)?;
    match value {
        Yaml::Array(values) => {
            for value in values {
                check_yaml_nodes(value, nodes_left)?;
            }
        }
        Yaml::Hash(values) => {
            for (key, value) in values {
                check_yaml_nodes(key, nodes_left)?;
                check_yaml_nodes(value, nodes_left)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn yaml_string(value: &Yaml) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn scalar_value(value: &Yaml) -> Option<String> {
    match value {
        Yaml::String(value) | Yaml::Real(value) => Some(value.clone()),
        Yaml::Integer(value) => Some(value.to_string()),
        Yaml::Boolean(value) => Some(value.to_string()),
        _ => None,
    }
}

fn string_list(value: &Yaml) -> Vec<String> {
    match value {
        Yaml::Array(values) => values.iter().filter_map(yaml_string).collect(),
        _ => yaml_string(value).into_iter().collect(),
    }
}

fn has_expression(value: &str) -> bool {
    value.contains("${{")
}

fn contains_expression(value: &Yaml) -> bool {
    match value {
        Yaml::String(value) => has_expression(value),
        Yaml::Array(values) => values.iter().any(contains_expression),
        Yaml::Hash(values) => values
            .iter()
            .any(|(key, value)| contains_expression(key) || contains_expression(value)),
        _ => false,
    }
}

type MatrixRow<'a> = Vec<(&'a str, &'a Yaml)>;
const MAX_MATRIX_JOBS: usize = 256;
const MAX_EXAMINED_MATRIX_CANDIDATES: usize = 4_096;

fn parse_matrix(matrix: &Yaml) -> MatrixSpec {
    if contains_expression(matrix) {
        return MatrixSpec::Dynamic;
    }
    let Some(mapping) = matrix.as_hash() else {
        return MatrixSpec::None;
    };
    let axes: Vec<_> = mapping
        .iter()
        .filter_map(|(key, values)| {
            let key = key.as_str()?;
            if matches!(key, "include" | "exclude") {
                return None;
            }
            Some((key, values.as_vec()?.as_slice()))
        })
        .collect();
    let excludes = matrix_rows(&matrix["exclude"]);
    let originals = cartesian_rows(&axes, &excludes);
    let mut rows = originals.clone();

    // Includes can overwrite values added by earlier includes, but original axes stay fixed.
    for include in matrix_rows(&matrix["include"]) {
        let mut matched = false;
        for (original, row) in originals.iter().zip(&mut rows) {
            if include.iter().any(|(key, value)| {
                original.iter().any(|(original_key, original_value)| {
                    key == original_key && value != original_value
                })
            }) {
                continue;
            }
            matched = true;
            for &(key, value) in &include {
                if let Some((_, previous)) = row.iter_mut().find(|(existing, _)| *existing == key) {
                    *previous = value;
                } else {
                    row.push((key, value));
                }
            }
        }
        if !matched && rows.len() < MAX_MATRIX_JOBS {
            rows.push(include);
        }
    }

    MatrixSpec::Static(
        rows.into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(key, value)| (key.to_owned(), matrix_value(value)))
                    .collect()
            })
            .collect(),
    )
}

fn matrix_rows(value: &Yaml) -> Vec<MatrixRow<'_>> {
    value
        .as_vec()
        .into_iter()
        .flatten()
        .filter_map(Yaml::as_hash)
        .map(|row| {
            row.iter()
                .filter_map(|(key, value)| Some((key.as_str()?, value)))
                .collect()
        })
        .collect()
}

fn cartesian_rows<'a>(
    axes: &[(&'a str, &'a [Yaml])],
    excludes: &[MatrixRow<'_>],
) -> Vec<MatrixRow<'a>> {
    if axes.is_empty() || axes.iter().any(|(_, values)| values.is_empty()) {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut row = Vec::with_capacity(axes.len());
    let mut choices: Vec<_> = axes.iter().map(|(_, values)| values.iter()).collect();
    let mut examined = 0;
    while rows.len() < MAX_MATRIX_JOBS && examined < MAX_EXAMINED_MATRIX_CANDIDATES {
        let axis = row.len();
        if let Some(value) = choices[axis].next() {
            examined += 1;
            row.push((axes[axis].0, value));
            if excludes
                .iter()
                .any(|pattern| pattern.iter().all(|pair| row.contains(pair)))
            {
                row.pop();
            } else if row.len() == axes.len() {
                rows.push(row.clone());
                row.pop();
            }
        } else {
            choices[axis] = axes[axis].1.iter();
            if row.pop().is_none() {
                break;
            }
        }
    }
    rows
}

fn matrix_value(value: &Yaml) -> String {
    scalar_value(value).unwrap_or_else(|| {
        let mut yaml = String::new();
        if YamlEmitter::new(&mut yaml).dump(value).is_err() {
            return String::new();
        }
        yaml.trim_start_matches("---\n").to_owned()
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeJobInput {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub html_url: String,
    pub steps_done: u16,
    pub steps_total: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct LayoutConfig {
    pub card_width: f32,
    pub single_card_height: f32,
    pub matrix_header_height: f32,
    pub matrix_row_height: f32,
    pub matrix_pad_v: f32,
    pub column_gap: f32,
    pub row_gap: f32,
    pub canvas_pad_x: f32,
    pub canvas_pad_y: f32,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            card_width: 240.0,
            single_card_height: 44.0,
            matrix_header_height: 30.0,
            matrix_row_height: 34.0,
            matrix_pad_v: 8.0,
            column_gap: 84.0,
            row_gap: 24.0,
            canvas_pad_x: 36.0,
            canvas_pad_y: 36.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowDag {
    pub workflow_name: Option<String>,
    pub workflow_file_name: String,
    pub triggers: Vec<String>,
    pub dispatch_inputs: Vec<DispatchInput>,
    pub has_workflow_dispatch: bool,
    pub nodes: Vec<DagNode>,
    pub edges: Vec<DagEdge>,
    pub canvas_width: f32,
    pub canvas_height: f32,
    pub yaml_loaded: bool,
    pub parse_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DagNode {
    pub index: usize,
    pub yaml_job_id: Option<String>,
    pub title: String,
    pub kind: DagNodeKind,
    pub column: usize,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub in_port: (f32, f32),
    pub out_port: (f32, f32),
    pub ancestors: Vec<usize>,
    pub descendants: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DagNodeKind {
    Single(RuntimeJobInput),
    Matrix {
        group_label: String,
        jobs: Vec<RuntimeJobInput>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct DagEdge {
    pub from: usize,
    pub to: usize,
    pub from_port: (f32, f32),
    pub to_port: (f32, f32),
}

pub fn build_workflow_dag(
    yaml: Option<&str>,
    workflow_path: &str,
    runtime_jobs: &[RuntimeJobInput],
    layout_config: LayoutConfig,
) -> WorkflowDag {
    let (workflow, parse_warning) = match yaml.map(parse_workflow_yaml).transpose() {
        Ok(workflow) => (workflow, None),
        Err(warning) => (None, Some(warning)),
    };
    let yaml_loaded = workflow.is_some();
    let mut nodes = Vec::new();
    let mut edges = BTreeSet::new();
    let mut standalone = Vec::new();

    if let Some(workflow) = &workflow {
        let job_indices: HashMap<_, _> = workflow
            .jobs
            .iter()
            .enumerate()
            .map(|(index, job)| (job.id.as_str(), index))
            .collect();
        let needs: Vec<Vec<_>> = workflow
            .jobs
            .iter()
            .map(|job| {
                job.needs
                    .iter()
                    .filter_map(|id| job_indices.get(id.as_str()).copied())
                    .collect()
            })
            .collect();
        let assignments = match_jobs(&workflow.jobs, &needs, runtime_jobs);
        let mut groups = vec![Vec::new(); workflow.jobs.len()];
        for (runtime, assignment) in runtime_jobs.iter().zip(assignments) {
            if let Some(index) = assignment {
                groups[index].push(runtime.clone());
            } else {
                standalone.push(runtime);
            }
        }

        let mut displayed = vec![None; workflow.jobs.len()];
        for (index, (job, mut group)) in workflow.jobs.iter().zip(groups).enumerate() {
            if group.is_empty() {
                continue;
            }
            displayed[index] = Some(nodes.len());
            let (title, kind) = if job.matrix != MatrixSpec::None || group.len() > 1 {
                let kind = DagNodeKind::Matrix {
                    group_label: format!("Matrix: {}", job.display_label),
                    jobs: group,
                };
                (job.display_label.clone(), kind)
            } else {
                let job = group.remove(0);
                (job.name.clone(), DagNodeKind::Single(job))
            };
            nodes.push(new_node(nodes.len(), Some(job.id.clone()), title, kind));
        }

        for (job, to) in displayed.iter().enumerate() {
            let Some(to) = *to else { continue };
            let mut seen = BTreeSet::from([job]);
            let mut pending = needs[job].clone();
            while let Some(predecessor) = pending.pop() {
                if !seen.insert(predecessor) {
                    continue;
                }
                if let Some(from) = displayed[predecessor] {
                    edges.insert((from, to));
                } else {
                    pending.extend(&needs[predecessor]);
                }
            }
        }
    } else {
        standalone.extend(runtime_jobs);
    }

    for job in standalone {
        nodes.push(new_node(
            nodes.len(),
            None,
            job.name.clone(),
            DagNodeKind::Single(job.clone()),
        ));
    }

    let (edges, canvas_width, canvas_height) =
        layout_nodes(&mut nodes, edges, yaml_loaded, layout_config);
    let ParsedWorkflow {
        name: workflow_name,
        triggers,
        dispatch_inputs,
        has_workflow_dispatch,
        ..
    } = workflow.unwrap_or_default();
    WorkflowDag {
        workflow_name,
        workflow_file_name: workflow_path.rsplit('/').next().unwrap_or_default().into(),
        triggers,
        dispatch_inputs,
        has_workflow_dispatch,
        nodes,
        edges,
        canvas_width,
        canvas_height,
        yaml_loaded,
        parse_warning,
    }
}

fn new_node(
    index: usize,
    yaml_job_id: Option<String>,
    title: String,
    kind: DagNodeKind,
) -> DagNode {
    DagNode {
        index,
        yaml_job_id,
        title,
        kind,
        column: 0,
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
        in_port: (0.0, 0.0),
        out_port: (0.0, 0.0),
        ancestors: Vec::new(),
        descendants: Vec::new(),
    }
}

fn match_jobs(
    jobs: &[YamlJobDef],
    needs: &[Vec<usize>],
    runtime: &[RuntimeJobInput],
) -> Vec<Option<usize>> {
    let mut assignments = vec![None; runtime.len()];
    let mut claimed = vec![false; jobs.len()];

    let mut claim = |index: usize, matches: &dyn Fn(&str) -> bool| {
        let job = &jobs[index];
        let can_group = job.matrix != MatrixSpec::None || job.is_reusable_call;
        for (runtime, assignment) in runtime.iter().zip(&mut assignments) {
            if !can_group && claimed[index] {
                break;
            }
            if assignment.is_none() && matches(&runtime.name) {
                *assignment = Some(index);
                claimed[index] = true;
            }
        }
    };

    for (index, job) in jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| !job.has_expression_name)
    {
        claim(index, &|name| name == job.display_label);
    }
    for (index, job) in jobs.iter().enumerate() {
        if let MatrixSpec::Static(rows) = &job.matrix
            && job.name.is_none()
        {
            let names: BTreeSet<_> = rows
                .iter()
                .map(|row| {
                    let values: Vec<_> = row.iter().map(|(_, value)| value.as_str()).collect();
                    format!("{} ({})", job.id, values.join(", "))
                })
                .collect();
            claim(index, &|name| names.contains(name));
        }
    }
    let dynamic_matrices = jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| job.matrix == MatrixSpec::Dynamic);
    for (index, job) in dynamic_matrices.clone() {
        let prefix = format!("{} (", job.id);
        claim(index, &|name| name.starts_with(&prefix));
    }
    for (index, job) in dynamic_matrices.filter(|(_, job)| job.display_label != job.id) {
        let prefix = format!("{} (", job.display_label);
        claim(index, &|name| name.starts_with(&prefix));
    }
    let templates: Vec<_> = jobs
        .iter()
        .map(|job| {
            job.name
                .as_deref()
                .filter(|name| has_expression(name))
                .and_then(template_literals)
        })
        .collect();
    for (index, template) in templates.iter().enumerate() {
        if let Some(literals) = template {
            claim(index, &|name| template_matches(literals, name));
        }
    }
    for (index, job) in jobs.iter().enumerate() {
        if matches!(job.matrix, MatrixSpec::Static(_)) && job.name.is_none() {
            let prefix = format!("{} (", job.id);
            claim(index, &|name| name.starts_with(&prefix));
        }
    }
    for (index, job) in jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| job.is_reusable_call)
    {
        let label = format!("{} / ", job.display_label);
        let id = format!("{} / ", job.id);
        claim(index, &|name| {
            name.starts_with(&label) || name.starts_with(&id)
        });
    }

    let dynamic: Vec<_> = jobs
        .iter()
        .enumerate()
        .filter_map(|(index, job)| {
            (job.matrix == MatrixSpec::Dynamic
                || (job.matrix != MatrixSpec::None
                    && job.has_expression_name
                    && templates[index].is_none()))
            .then_some(index)
        })
        .collect();
    if !dynamic.is_empty() {
        match_residual_jobs(&dynamic, jobs, needs, runtime, &mut assignments);
    }
    assignments
}

fn template_literals(mut template: &str) -> Option<Vec<&str>> {
    let mut literals = Vec::new();
    while let Some((literal, expression)) = template.split_once("${{") {
        literals.push(literal);
        let mut in_string = false;
        let end = expression
            .char_indices()
            .find(|&(index, ch)| {
                if ch == '\'' {
                    in_string = !in_string;
                }
                !in_string && ch == '}' && expression[index..].starts_with("}}")
            })?
            .0;
        template = &expression[end + 2..];
    }
    literals.push(template);
    literals
        .iter()
        .any(|literal| !literal.trim().is_empty())
        .then_some(literals)
}

fn template_matches(literals: &[&str], name: &str) -> bool {
    let [prefix, middle @ .., suffix] = literals else {
        return false;
    };
    let Some(mut remaining) = name
        .strip_prefix(prefix)
        .and_then(|name| name.strip_suffix(suffix))
    else {
        return false;
    };
    for literal in middle {
        let Some((_, rest)) = remaining.split_once(literal) else {
            return false;
        };
        remaining = rest;
    }
    true
}

fn match_residual_jobs(
    dynamic: &[usize],
    jobs: &[YamlJobDef],
    needs: &[Vec<usize>],
    runtime: &[RuntimeJobInput],
    assignments: &mut [Option<usize>],
) {
    let mut completions: Vec<Vec<_>> = vec![Vec::new(); needs.len()];
    let mut pending = Vec::new();
    for (index, (job, assignment)) in runtime.iter().zip(assignments.iter()).enumerate() {
        if let Some(yaml_index) = *assignment {
            completions[yaml_index].push(job.completed_at.as_deref().and_then(timestamp_millis));
        } else {
            pending.push((job.started_at.as_deref().and_then(timestamp_millis), index));
        }
    }
    if let [candidate] = *dynamic {
        const CLOCK_SKEW_MS: i64 = 5_000;
        let predecessors = &needs[candidate];
        let latest = predecessors
            .iter()
            .flat_map(|&id| completions[id].iter().copied().flatten())
            .max();
        let all_completed = !predecessors.is_empty()
            && predecessors.iter().all(|&id| {
                !completions[id].is_empty() && completions[id].iter().all(Option::is_some)
            });
        let prefixless = jobs[candidate]
            .name
            .as_deref()
            .is_some_and(|name| name.trim_start().starts_with("${{"));
        for (start, index) in pending {
            let on_time = start
                .zip(latest)
                .map(|(start, end)| start + CLOCK_SKEW_MS >= end);
            if on_time != Some(false) && (prefixless || (all_completed && on_time == Some(true))) {
                assignments[index] = Some(candidate);
            }
        }
        return;
    }

    pending.sort_unstable();
    for (start, index) in pending {
        let Some(start) = start else { continue };
        let mut best = None;
        for &candidate in dynamic {
            let mut latest = None;
            let eligible = !needs[candidate].is_empty()
                && needs[candidate].iter().all(|&predecessor| {
                    let times = &completions[predecessor];
                    !times.is_empty()
                        && times.iter().all(|&time| {
                            latest = latest.max(time);
                            time.is_some_and(|time| time <= start)
                        })
                });
            if eligible && best.is_none_or(|(previous, _)| latest > previous) {
                best = Some((latest, candidate));
            }
        }
        if let Some((_, candidate)) = best {
            assignments[index] = Some(candidate);
            completions[candidate].push(
                runtime[index]
                    .completed_at
                    .as_deref()
                    .and_then(timestamp_millis),
            );
        }
    }
}

fn layout_nodes(
    nodes: &mut [DagNode],
    connections: BTreeSet<(usize, usize)>,
    yaml_loaded: bool,
    config: LayoutConfig,
) -> (Vec<DagEdge>, f32, f32) {
    let mut incoming = vec![Vec::new(); nodes.len()];
    let mut outgoing = vec![Vec::new(); nodes.len()];
    for &(from, to) in &connections {
        outgoing[from].push(to);
        incoming[to].push(from);
    }
    if yaml_loaded {
        assign_columns(nodes, &incoming, &outgoing);
    } else if !nodes.is_empty() {
        let rows = (nodes.len() - 1).isqrt() + 1;
        let columns = nodes.len().div_ceil(rows);
        for node in &mut *nodes {
            node.column = node.index % columns;
        }
    }

    let column_count = nodes.iter().map(|node| node.column + 1).max().unwrap_or(0);
    let mut columns = vec![Vec::new(); column_count];
    for node in &*nodes {
        columns[node.column].push(node.index);
    }
    if !connections.is_empty() {
        for _ in 0..2 {
            order_columns(nodes, &mut columns, &incoming, false);
            order_columns(nodes, &mut columns, &outgoing, true);
        }
    }

    let mut right = config.canvas_pad_x;
    let mut bottom = config.canvas_pad_y;
    for (column, indices) in columns.iter().enumerate() {
        let x = config.canvas_pad_x + column as f32 * (config.card_width + config.column_gap);
        let mut y = config.canvas_pad_y;
        for &index in indices {
            let node = &mut nodes[index];
            let (height, port_offset) = match &node.kind {
                DagNodeKind::Single(_) => {
                    (config.single_card_height, config.single_card_height / 2.0)
                }
                DagNodeKind::Matrix { jobs, .. } => (
                    config.matrix_header_height
                        + 2.0 * config.matrix_pad_v
                        + config.matrix_row_height * jobs.len() as f32,
                    config.matrix_header_height
                        + config.matrix_pad_v
                        + config.matrix_row_height / 2.0,
                ),
            };
            node.x = x;
            node.y = y;
            node.width = config.card_width;
            node.height = height;
            node.in_port = (x, y + port_offset);
            node.out_port = (x + node.width, y + port_offset);
            node.ancestors = reachable(index, &incoming);
            node.descendants = reachable(index, &outgoing);
            right = right.max(x + node.width);
            bottom = bottom.max(y + node.height);
            y += node.height + config.row_gap;
        }
    }
    let edges = connections
        .into_iter()
        .map(|(from, to)| DagEdge {
            from,
            to,
            from_port: nodes[from].out_port,
            to_port: nodes[to].in_port,
        })
        .collect();
    (
        edges,
        right + config.canvas_pad_x,
        bottom + config.canvas_pad_y,
    )
}

fn assign_columns(nodes: &mut [DagNode], incoming: &[Vec<usize>], outgoing: &[Vec<usize>]) {
    let mut indegree: Vec<_> = incoming.iter().map(Vec::len).collect();
    let mut ready: VecDeque<_> = (0..nodes.len())
        .filter(|&index| indegree[index] == 0)
        .collect();
    let mut processed = vec![false; nodes.len()];
    for _ in 0..nodes.len() {
        // A cycle can stall Kahn's queue. Resume in declaration order and retain its edges.
        let Some(index) = ready
            .pop_front()
            .or_else(|| processed.iter().position(|&done| !done))
        else {
            break;
        };
        processed[index] = true;
        for &next in &outgoing[index] {
            if !processed[next] {
                nodes[next].column = nodes[next].column.max(nodes[index].column + 1);
                indegree[next] -= 1;
                if indegree[next] == 0 {
                    ready.push_back(next);
                }
            }
        }
    }
}

fn order_columns(
    nodes: &[DagNode],
    columns: &mut [Vec<usize>],
    neighbors: &[Vec<usize>],
    backwards: bool,
) {
    let mut ranks = vec![0; nodes.len()];
    let mut scores = vec![0.0_f64; nodes.len()];
    for column in &*columns {
        for (rank, &node) in column.iter().enumerate() {
            ranks[node] = rank;
        }
    }
    for step in 0..columns.len() {
        let column = if backwards {
            columns.len() - 1 - step
        } else {
            step
        };
        for &node in &columns[column] {
            let (sum, count) = neighbors[node]
                .iter()
                .filter(|&&other| nodes[other].column != column)
                .fold((0.0, 0), |(sum, count), &other| {
                    (sum + ranks[other] as f64, count + 1)
                });
            scores[node] = if count == 0 {
                ranks[node] as f64
            } else {
                sum / f64::from(count)
            };
        }
        columns[column].sort_by(|&left, &right| {
            scores[left]
                .total_cmp(&scores[right])
                .then(left.cmp(&right))
        });
        for (rank, &node) in columns[column].iter().enumerate() {
            ranks[node] = rank;
        }
    }
}

fn reachable(start: usize, adjacency: &[Vec<usize>]) -> Vec<usize> {
    if adjacency[start].is_empty() {
        return Vec::new();
    }
    let mut reached = BTreeSet::from([start]);
    let mut pending = adjacency[start].clone();
    while let Some(index) = pending.pop() {
        if reached.insert(index) {
            pending.extend(&adjacency[index]);
        }
    }
    reached.remove(&start);
    reached.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHAROS_WORKFLOW: &str = r#"
name: Pull Request Checks
on:
  pull_request:
    branches: [main]
    types: [opened, synchronize, reopened, ready_for_review]
jobs:
  secrets:
    runs-on: ubuntu-latest
  prepare:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.matrix.outputs.matrix }}
  validation:
    name: ${{ matrix.lane }}${{ matrix.shard && format(' ({0}/{1})', matrix.shard, matrix.shardCount) || '' }}
    needs: prepare
    if: ${{ needs.prepare.outputs.docs_only != 'true' && fromJSON(needs.prepare.outputs.matrix).include[0] != null }}
    strategy:
      fail-fast: false
      max-parallel: 14
      matrix: ${{ fromJSON(needs.prepare.outputs.matrix) }}
  pages-artifact:
    name: Pages artifact
    needs: prepare
    if: ${{ needs.prepare.outputs.pages_artifact_required == 'true' }}
  pr-gate:
    name: PR gate
    if: ${{ always() }}
    needs: [secrets, prepare, validation, pages-artifact]
"#;

    fn runtime(names: &[&str]) -> Vec<RuntimeJobInput> {
        names
            .iter()
            .enumerate()
            .map(|(index, &name)| RuntimeJobInput {
                id: index as u64 + 1,
                name: name.into(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                started_at: None,
                completed_at: None,
                html_url: format!(
                    "https://github.com/owner/repo/actions/runs/1/job/{}",
                    index + 1
                ),
                steps_done: 0,
                steps_total: 0,
            })
            .collect()
    }

    fn build(yaml: Option<&str>, jobs: &[RuntimeJobInput]) -> WorkflowDag {
        build_workflow_dag(
            yaml,
            ".github/workflows/pull-request-checks.yml",
            jobs,
            LayoutConfig::default(),
        )
    }

    fn edge_indices(dag: &WorkflowDag) -> Vec<(usize, usize)> {
        dag.edges.iter().map(|edge| (edge.from, edge.to)).collect()
    }

    fn matrix_jobs<'a>(node: &'a DagNode, expected_label: &str) -> &'a [RuntimeJobInput] {
        let DagNodeKind::Matrix { group_label, jobs } = &node.kind else {
            panic!("Expected a matrix node, got {node:?}");
        };
        assert_eq!(group_label, expected_label);
        jobs
    }

    fn assert_geometry(dag: &WorkflowDag, config: LayoutConfig) {
        for (index, node) in dag.nodes.iter().enumerate() {
            assert_eq!(node.index, index);
            assert!(node.x >= config.canvas_pad_x && node.y >= config.canvas_pad_y);
            assert!(node.x + node.width + config.canvas_pad_x <= dag.canvas_width);
            assert!(node.y + node.height + config.canvas_pad_y <= dag.canvas_height);
            let port_y = node.y
                + match &node.kind {
                    DagNodeKind::Single(_) => config.single_card_height / 2.0,
                    DagNodeKind::Matrix { .. } => {
                        config.matrix_header_height
                            + config.matrix_pad_v
                            + config.matrix_row_height / 2.0
                    }
                };
            assert_eq!(node.in_port, (node.x, port_y));
            assert_eq!(node.out_port, (node.x + node.width, port_y));
            for other in &dag.nodes[..index] {
                assert!(
                    node.x + node.width + config.column_gap <= other.x
                        || other.x + other.width + config.column_gap <= node.x
                        || node.y + node.height + config.row_gap <= other.y
                        || other.y + other.height + config.row_gap <= node.y
                );
            }
        }
        for edge in &dag.edges {
            assert_eq!(edge.from_port, dag.nodes[edge.from].out_port);
            assert_eq!(edge.to_port, dag.nodes[edge.to].in_port);
        }
    }

    #[test]
    fn pharos_graph_groups_validation_lanes_and_keeps_dependencies() {
        let parsed = parse_workflow_yaml(PHAROS_WORKFLOW).unwrap();
        assert_eq!(parsed.triggers, ["pull_request"]);
        let validation = &parsed.jobs[2];
        assert_eq!(validation.id, "validation");
        assert_eq!(validation.order, 2);
        assert_eq!(validation.matrix, MatrixSpec::Dynamic);
        assert!(validation.has_expression_name);
        assert_eq!(validation.needs, ["prepare"]);
        assert_eq!(
            parsed.jobs[4].needs,
            ["secrets", "prepare", "validation", "pages-artifact"]
        );

        let jobs = runtime(&[
            "secrets",
            "prepare",
            "static-compile",
            "static-guards",
            "tests (1/3)",
            "tests (2/3)",
            "tests (3/3)",
            "v9-resource",
            "Pages artifact",
            "PR gate",
        ]);
        let dag = build(Some(PHAROS_WORKFLOW), &jobs);
        assert!(dag.yaml_loaded);
        assert_eq!(dag.parse_warning, None);
        assert_eq!(dag.workflow_name.as_deref(), Some("Pull Request Checks"));
        assert_eq!(dag.workflow_file_name, "pull-request-checks.yml");
        assert_eq!(
            dag.nodes
                .iter()
                .map(|node| (node.yaml_job_id.as_deref().unwrap(), node.column))
                .collect::<Vec<_>>(),
            [
                ("secrets", 0),
                ("prepare", 0),
                ("validation", 1),
                ("pages-artifact", 1),
                ("pr-gate", 2)
            ]
        );
        assert_eq!(
            matrix_jobs(&dag.nodes[2], "Matrix: validation"),
            &jobs[2..8]
        );
        assert_eq!(
            edge_indices(&dag),
            [(0, 4), (1, 2), (1, 3), (1, 4), (2, 4), (3, 4)]
        );
        assert_eq!(dag.nodes[0].descendants, [4]);
        assert_eq!(dag.nodes[1].descendants, [2, 3, 4]);
        assert_eq!(dag.nodes[2].ancestors, [1]);
        assert_eq!(dag.nodes[2].descendants, [4]);
        assert_eq!(dag.nodes[4].ancestors, [0, 1, 2, 3]);
        assert!(dag.nodes[4].descendants.is_empty());
        assert_geometry(&dag, LayoutConfig::default());

        let without_pages: Vec<_> = jobs
            .into_iter()
            .filter(|job| job.name != "Pages artifact")
            .collect();
        let dag = build(Some(PHAROS_WORKFLOW), &without_pages);
        assert_eq!(dag.nodes.len(), 4);
        assert_eq!(edge_indices(&dag), [(0, 3), (1, 2), (1, 3), (2, 3)]);
        assert_geometry(&dag, LayoutConfig::default());
    }

    #[test]
    fn expands_static_matrix_and_matches_runtime_suffixes() {
        let yaml = r#"
jobs:
  build:
    strategy:
      matrix:
        os: [ubuntu, macos]
        arch: [x64, arm64]
        exclude:
          - {os: macos, arch: arm64}
        include:
          - {flavor: base}
          - {os: ubuntu, arch: arm64, flavor: wide}
          - {os: windows, arch: arm64}
          - {os: macos, arch: arm64, flavor: restored}
"#;
        let parsed = parse_workflow_yaml(yaml).unwrap();
        let MatrixSpec::Static(rows) = &parsed.jobs[0].matrix else {
            panic!("Expected static matrix");
        };
        let row_values: Vec<Vec<_>> = rows
            .iter()
            .map(|row| row.iter().map(|(_, value)| value.as_str()).collect())
            .collect();
        assert_eq!(
            row_values,
            [
                vec!["ubuntu", "x64", "base"],
                vec!["ubuntu", "arm64", "wide"],
                vec!["macos", "x64", "base"],
                vec!["windows", "arm64"],
                vec!["macos", "arm64", "restored"],
            ]
        );

        let jobs = runtime(&[
            "build (ubuntu, x64, base)",
            "build (linux, legacy)",
            "unexpected",
        ]);
        let dag = build(Some(yaml), &jobs);
        assert_eq!(matrix_jobs(&dag.nodes[0], "Matrix: build"), &jobs[..2]);
        assert_eq!(dag.nodes[1].yaml_job_id, None);
        assert_eq!(dag.nodes[1].kind, DagNodeKind::Single(jobs[2].clone()));
    }

    #[test]
    fn handles_include_only_matrices_dynamic_axes_and_the_combination_limit() {
        let yaml = r#"
jobs:
  include-only:
    strategy:
      matrix:
        include:
          - {site: production}
          - {site: staging}
  dynamic-axis:
    strategy:
      matrix:
        site: ${{ fromJSON(needs.setup.outputs.sites) }}
  dynamic-entry:
    strategy:
      matrix:
        include:
          - site: ${{ inputs.site }}
"#;
        let jobs = parse_workflow_yaml(yaml).unwrap().jobs;
        assert_eq!(
            jobs[0].matrix,
            MatrixSpec::Static(vec![
                vec![("site".into(), "production".into())],
                vec![("site".into(), "staging".into())]
            ])
        );
        assert_eq!(jobs[1].matrix, MatrixSpec::Dynamic);
        assert_eq!(jobs[2].matrix, MatrixSpec::Dynamic);

        let versions: Vec<_> = (0..300).map(|version| version.to_string()).collect();
        let yaml = format!(
            "jobs:\n  build:\n    strategy:\n      matrix:\n        os: [ubuntu, macos]\n        version: [{}]\n        exclude: [{{os: ubuntu}}]\n",
            versions.join(", ")
        );
        let parsed = parse_workflow_yaml(&yaml).unwrap();
        let MatrixSpec::Static(rows) = &parsed.jobs[0].matrix else {
            panic!("Expected static matrix");
        };
        assert_eq!(rows.len(), 256);
        assert_eq!(
            rows[0],
            [
                ("os".into(), "macos".into()),
                ("version".into(), "0".into())
            ]
        );
        assert_eq!(rows[255][1], ("version".into(), "255".into()));
    }

    #[test]
    fn bounds_examined_matrix_candidates_even_when_they_are_excluded() {
        let lanes = (0..64).map(|lane| lane.to_string()).collect::<Vec<_>>();
        let excludes = lanes
            .iter()
            .map(|lane| format!("{{mode: blocked, lane: {lane}}}"))
            .collect::<Vec<_>>()
            .join(", ");
        for (versions, expected) in [(62, 63), (64, 0)] {
            let yaml = format!(
                "jobs:\n  build:\n    strategy:\n      matrix:\n        mode: [blocked, allowed]\n        version: [{}]\n        lane: [{}]\n        exclude: [{excludes}]\n",
                lanes[..versions].join(", "),
                lanes.join(", "),
            );
            let parsed = parse_workflow_yaml(&yaml).unwrap();
            let MatrixSpec::Static(rows) = &parsed.jobs[0].matrix else {
                panic!("Expected static matrix");
            };
            assert_eq!(rows.len(), expected, "{versions} versions");
            assert!(rows.iter().all(|row| row[0].1 == "allowed"));
        }
    }

    #[test]
    fn accepts_ordinary_yaml_anchors_and_alias_like_scalar_text() {
        let yaml = format!(
            "labels: &labels [build]\ncopy: &copy [*labels]\nname: '{}'\njobs:\n  build: {{needs: *labels}}\n",
            "*literal ".repeat(MAX_YAML_ALIASES + 1),
        );
        let workflow = parse_workflow_yaml(&yaml).unwrap();
        assert_eq!(workflow.jobs[0].needs, ["build"]);
    }

    #[test]
    fn rejects_yaml_over_the_complexity_budgets_and_uses_job_list_fallback() {
        let byte_limit = " ".repeat(MAX_YAML_BYTES + 1);
        let node_limit = format!(
            "values: [{}]\njobs: {{build: {{}}}}",
            "0,".repeat(MAX_YAML_NODES)
        );
        let depth_limit = format!(
            "values: {}0{}\njobs: {{build: {{}}}}",
            "[".repeat(MAX_YAML_DEPTH),
            "]".repeat(MAX_YAML_DEPTH),
        );
        let expanded_depth_limit = format!(
            "value: &nested {}0{}\nvalues: {}*nested{}\njobs: {{build: {{}}}}",
            "[".repeat(MAX_YAML_DEPTH / 2),
            "]".repeat(MAX_YAML_DEPTH / 2),
            "[".repeat(MAX_YAML_DEPTH / 2),
            "]".repeat(MAX_YAML_DEPTH / 2),
        );
        let alias_limit = format!(
            "value: &alias 0\nvalues: [{}]\njobs: {{build: {{}}}}",
            "*alias,".repeat(MAX_YAML_ALIASES + 1),
        );
        let expanded_nodes_limit = format!(
            "value: &alias [{}]\nvalues: [{}]\njobs: {{build: {{}}}}",
            "0,".repeat(1_000),
            "*alias,".repeat(20),
        );
        let expanded_bytes_limit = format!(
            "value: &alias '{}'\nvalues: [{}]\njobs: {{build: {{}}}}",
            "x".repeat(MAX_YAML_BYTES / 2),
            "*alias,".repeat(7),
        );
        let jobs = runtime(&["build"]);
        for yaml in [
            byte_limit,
            node_limit,
            depth_limit,
            expanded_depth_limit,
            alias_limit,
            expanded_nodes_limit,
            expanded_bytes_limit,
        ] {
            assert_eq!(
                parse_workflow_yaml(&yaml),
                Err(YAML_COMPLEXITY_ERROR.into())
            );
            let dag = build(Some(&yaml), &jobs);
            assert!(!dag.yaml_loaded);
            assert_eq!(dag.parse_warning.as_deref(), Some(YAML_COMPLEXITY_ERROR));
            assert!(dag.edges.is_empty());
            assert_eq!(dag.nodes[0].kind, DagNodeKind::Single(jobs[0].clone()));
            assert_eq!(dag.nodes[0].yaml_job_id, None);
        }
    }

    #[test]
    fn exact_name_wins_over_expression_templates() {
        let yaml = r#"
jobs:
  templated:
    name: Build (${{ format('}}{0}', matrix.os) }})
    strategy:
      matrix:
        os: [ubuntu, macos]
  exact:
    name: Build (macos)
"#;
        let jobs = runtime(&["Build (macos)", "Build (ubuntu)", "Build (other"]);
        let dag = build(Some(yaml), &jobs);
        assert_eq!(dag.nodes[0].title, "templated");
        assert_eq!(matrix_jobs(&dag.nodes[0], "Matrix: templated"), &jobs[1..2]);
        assert_eq!(dag.nodes[1].yaml_job_id.as_deref(), Some("exact"));
        assert_eq!(dag.nodes[1].kind, DagNodeKind::Single(jobs[0].clone()));
        assert_eq!(dag.nodes[2].yaml_job_id, None);

        let literals =
            template_literals("${{ matrix.a }} on ${{ matrix.b }} / ${{ matrix.c }}").unwrap();
        assert!(template_matches(&literals, "test on linux / x64"));
        assert!(!template_matches(&literals, "test / x64 on linux"));
    }

    #[test]
    fn groups_reusable_workflow_jobs_by_caller_label_and_id() {
        let yaml = r#"
jobs:
  caller:
    name: Workflow call
    uses: ./.github/workflows/reusable.yml
  finish:
    needs: caller
"#;
        let jobs = runtime(&["caller / first", "Workflow call / second", "finish"]);
        let parsed = parse_workflow_yaml(yaml).unwrap();
        assert!(parsed.jobs[0].is_reusable_call);
        let dag = build(Some(yaml), &jobs);
        assert_eq!(
            matrix_jobs(&dag.nodes[0], "Matrix: Workflow call"),
            &jobs[..2]
        );
        assert_eq!(dag.nodes[1].column, 1);
        assert_eq!(edge_indices(&dag), [(0, 1)]);
    }

    #[test]
    fn parses_trigger_forms_and_dispatch_input_types() {
        for (yaml, expected) in [
            ("on: push", vec!["push"]),
            (
                "on: [push, workflow_dispatch]",
                vec!["push", "workflow_dispatch"],
            ),
            (
                "true: {workflow_dispatch: null, pull_request: null}",
                vec!["workflow_dispatch", "pull_request"],
            ),
        ] {
            let parsed = parse_workflow_yaml(&format!("{yaml}\njobs: {{}}\n")).unwrap();
            assert_eq!(parsed.triggers, expected);
            assert_eq!(
                parsed.has_workflow_dispatch,
                expected.contains(&"workflow_dispatch")
            );
        }
        let yaml = r#"
on:
  pull_request:
  workflow_dispatch:
    inputs:
      message: {description: Release note, type: string, required: true, default: Ready}
      enabled: {type: boolean, default: false}
      replicas: {type: number, default: 2.5}
      mode: {type: choice, options: [safe, fast], default: safe}
      target: {type: environment}
jobs: {}
"#;
        let dag = build(Some(yaml), &[]);
        assert!(dag.has_workflow_dispatch);
        assert_eq!(dag.triggers, ["pull_request", "workflow_dispatch"]);
        assert_eq!(
            dag.dispatch_inputs,
            [
                DispatchInput {
                    name: "message".into(),
                    description: Some("Release note".into()),
                    required: true,
                    default: Some("Ready".into()),
                    kind: DispatchInputKind::String
                },
                DispatchInput {
                    name: "enabled".into(),
                    description: None,
                    required: false,
                    default: Some("false".into()),
                    kind: DispatchInputKind::Boolean
                },
                DispatchInput {
                    name: "replicas".into(),
                    description: None,
                    required: false,
                    default: Some("2.5".into()),
                    kind: DispatchInputKind::Number
                },
                DispatchInput {
                    name: "mode".into(),
                    description: None,
                    required: false,
                    default: Some("safe".into()),
                    kind: DispatchInputKind::Choice(vec!["safe".into(), "fast".into()])
                },
                DispatchInput {
                    name: "target".into(),
                    description: None,
                    required: false,
                    default: None,
                    kind: DispatchInputKind::Environment
                },
            ]
        );
    }

    #[test]
    fn matches_parallel_dynamic_matrices_by_id_display_label_and_name_template() {
        let yaml = r#"
jobs:
  build:
    name: test
    strategy:
      matrix: ${{ inputs.builds }}
  test:
    name: Test suite
    strategy:
      matrix: ${{ inputs.tests }}
  deploy:
    name: Deploy ${{ matrix.target }} to staging
    strategy:
      matrix: ${{ inputs.deploys }}
"#;
        let mut jobs = runtime(&[
            "test (linux)",
            "build (linux)",
            "Deploy web to staging",
            "Test suite (macos)",
            "unrelated",
        ]);
        jobs[4].started_at = Some("2026-11-29T12:00:00Z".into());
        let dag = build(Some(yaml), &jobs);
        assert_eq!(matrix_jobs(&dag.nodes[0], "Matrix: test"), &jobs[1..2]);
        assert_eq!(
            matrix_jobs(&dag.nodes[1], "Matrix: Test suite"),
            &[jobs[0].clone(), jobs[3].clone()]
        );
        assert_eq!(matrix_jobs(&dag.nodes[2], "Matrix: deploy"), &jobs[2..3]);
        assert_eq!(dag.nodes[3].kind, DagNodeKind::Single(jobs[4].clone()));
        assert_eq!(dag.nodes[3].yaml_job_id, None);
    }

    #[test]
    fn guards_single_dynamic_residuals_by_name_and_predecessor_timing() {
        let yaml = r#"
jobs:
  setup: {}
  validation:
    name: NAME
    needs: setup
    strategy:
      matrix: ${{ inputs.lanes }}
"#;
        let mut jobs = runtime(&[
            "setup",
            "too early",
            "within skew",
            "on time",
            "no timestamp",
        ]);
        jobs[0].completed_at = Some("2026-11-29T12:00:10.500Z".into());
        jobs[1].started_at = Some("2026-11-29T12:00:05.499Z".into());
        jobs[2].started_at = Some("2026-11-29T12:00:05.500Z".into());
        jobs[3].started_at = Some("2026-11-29T12:00:11Z".into());

        for (name, matrix_end) in [("${{ matrix.lane }}", 5), ("Validation suite", 4)] {
            let dag = build(Some(&yaml.replace("NAME", name)), &jobs);
            let label = if matrix_end == 5 { "validation" } else { name };
            assert_eq!(
                matrix_jobs(&dag.nodes[1], &format!("Matrix: {label}")),
                &jobs[2..matrix_end],
            );
            assert_eq!(dag.nodes[2].kind, DagNodeKind::Single(jobs[1].clone()));
            assert_eq!(dag.nodes[2].yaml_job_id, None);
            if matrix_end == 4 {
                assert_eq!(dag.nodes[3].kind, DagNodeKind::Single(jobs[4].clone()));
                assert_eq!(dag.nodes[3].yaml_job_id, None);
            }
        }
    }

    #[test]
    fn assigns_multiple_dynamic_matrices_by_latest_predecessor_completion() {
        let yaml = r#"
jobs:
  prepare-early: {}
  prepare-late:
    strategy:
      matrix:
        lane: [one, two]
  early:
    needs: prepare-early
    strategy:
      matrix: ${{ fromJSON(needs.prepare-early.outputs.matrix) }}
  late:
    needs: [prepare-early, prepare-late]
    strategy:
      matrix: ${{ fromJSON(needs.prepare-late.outputs.matrix) }}
  equal-stage:
    needs: prepare-late
    strategy:
      matrix: ${{ fromJSON(needs.prepare-late.outputs.matrix) }}
"#;
        let mut jobs = runtime(&[
            "late one",
            "early one",
            "too early",
            "no timestamp",
            "prepare-early",
            "prepare-late (one)",
            "prepare-late (two)",
            "late two",
        ]);
        let timestamp = |second| Some(format!("2026-11-29T12:00:{second:02}Z"));
        jobs[0].started_at = timestamp(4);
        jobs[1].started_at = timestamp(3);
        jobs[2].started_at = timestamp(0);
        jobs[4].completed_at = timestamp(1);
        jobs[5].completed_at = timestamp(2);
        jobs[6].completed_at = Some("2026-11-29T12:00:04.000Z".into());
        jobs[7].started_at = timestamp(5);

        let dag = build(Some(yaml), &jobs);
        assert_eq!(matrix_jobs(&dag.nodes[2], "Matrix: early"), &jobs[1..2]);
        assert_eq!(
            matrix_jobs(&dag.nodes[3], "Matrix: late"),
            &[jobs[0].clone(), jobs[7].clone()]
        );
        assert_eq!(dag.nodes[4].kind, DagNodeKind::Single(jobs[2].clone()));
        assert_eq!(dag.nodes[5].kind, DagNodeKind::Single(jobs[3].clone()));
        assert_eq!(edge_indices(&dag), [(0, 2), (0, 3), (1, 3)]);
    }

    #[test]
    fn bridges_transitive_skipped_dependencies_and_deduplicates_edges() {
        let yaml = r#"
jobs:
  done: {needs: [skip-one, skip-two, active]}
  skip-one: {needs: active}
  skip-two: {needs: [skip-one, active]}
  active: {needs: root}
  root: {}
"#;
        let dag = build(Some(yaml), &runtime(&["done", "active", "root"]));
        assert_eq!(edge_indices(&dag), [(1, 0), (2, 1)]);
        assert_eq!(
            dag.nodes.iter().map(|node| node.column).collect::<Vec<_>>(),
            [2, 1, 0]
        );
        assert_eq!(dag.nodes[0].ancestors, [1, 2]);
        assert_eq!(dag.nodes[2].descendants, [0, 1]);
    }

    #[test]
    fn cycle_does_not_prevent_layout_or_include_the_node_in_its_own_reachability() {
        let yaml = "jobs:\n  a: {needs: b}\n  b: {needs: a}\n  c: {needs: b}\n";
        let dag = build(Some(yaml), &runtime(&["a", "b", "c"]));
        assert_eq!(edge_indices(&dag), [(0, 1), (1, 0), (1, 2)]);
        assert_eq!(dag.nodes[0].ancestors, [1]);
        assert_eq!(dag.nodes[0].descendants, [1, 2]);
        assert_eq!(dag.nodes[2].ancestors, [0, 1]);
        assert_geometry(&dag, LayoutConfig::default());
    }

    #[test]
    fn barycenter_reorders_a_column_to_reduce_crossings() {
        let yaml = "jobs:\n  a: {}\n  b: {}\n  x: {needs: b}\n  y: {needs: a}\n";
        let dag = build(Some(yaml), &runtime(&["a", "b", "x", "y"]));
        let [a, b, x, y] = dag.nodes.as_slice() else {
            panic!("Expected four nodes");
        };
        assert!(a.y < b.y);
        assert!(y.y < x.y);
        assert_eq!(a.out_port.1, y.in_port.1);
        assert_eq!(b.out_port.1, x.in_port.1);
    }

    #[test]
    fn missing_and_invalid_yaml_keep_all_jobs_in_a_balanced_grid() {
        let jobs = runtime(&["one", "two", "three", "four", "five", "six", "seven"]);
        let config = LayoutConfig {
            column_gap: 20.0,
            row_gap: 11.0,
            ..LayoutConfig::default()
        };
        for yaml in [None, Some("jobs: ["), Some("not a workflow")] {
            let dag = build_workflow_dag(yaml, "checks.yml", &jobs, config);
            assert!(!dag.yaml_loaded);
            assert_eq!(dag.parse_warning.is_some(), yaml.is_some());
            assert!(dag.edges.is_empty());
            assert_eq!(dag.nodes.len(), jobs.len());
            let mut counts = [0; 3];
            for (node, job) in dag.nodes.iter().zip(&jobs) {
                assert_eq!(node.yaml_job_id, None);
                assert_eq!(node.kind, DagNodeKind::Single(job.clone()));
                counts[node.column] += 1;
            }
            assert_eq!(counts, [3, 2, 2]);
            assert_geometry(&dag, config);
        }
    }

    #[test]
    fn zero_jobs_produce_an_empty_canvas() {
        for yaml in [None, Some(PHAROS_WORKFLOW)] {
            let dag = build(yaml, &[]);
            assert!(dag.nodes.is_empty());
            assert!(dag.edges.is_empty());
            assert_eq!(dag.canvas_width, 72.0);
            assert_eq!(dag.canvas_height, 72.0);
            assert_eq!(dag.yaml_loaded, yaml.is_some());
        }
    }
}
