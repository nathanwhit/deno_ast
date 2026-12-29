// Copyright 2018-2024 the Deno authors. All rights reserved. MIT license.

//! Adjusts comments so oxc's codegen prints them like swc did.
//!
//! oxc's codegen prints each comment with the node that owns it, so it
//! doesn't print the comments of nodes a transform removed or replaced. Like
//! swc, this keeps:
//! - The file's header comments when a transform removes the first statement
//!   (ex. an `import type`), which lost license headers.
//! - The comments of a node replaced by one at the same position (ex. an
//!   import transformed to a variable declaration).
//!
//! - The comments after the program's last statement when a transform
//!   removes it (ex. a commented out block after a type alias), which are
//!   printed at the end of the program.
//!
//! It also moves the header above the helpers inlined at the start of the
//! file. Like swc, the comments of other removed statements (ex. the JSDoc of
//! an interface, or a `// @ts-ignore`) are dropped rather than printed above
//! an unrelated statement.

use oxc::ast::AstKind;
use oxc::ast::CommentKind;
use oxc::ast::CommentPlacement;
use oxc::ast::ast::*;
use oxc::ast_visit::Visit;
use oxc::span::GetSpan;
use oxc::syntax::node::NodeId;

use crate::emit::line_starts;
use std::collections::HashMap;
use std::collections::HashSet;

/// Positions comments can be attached to in the program before it's
/// transformed.
pub(super) struct CommentAnchors {
  /// Start of the first statement.
  first_statement_start: Option<u32>,
  /// The node and span of the last statement.
  last_statement: Option<(NodeId, Span)>,
}

impl CommentAnchors {
  pub fn collect(program: &Program<'_>) -> Self {
    CommentAnchors {
      first_statement_start: program.body.first().map(|s| s.span().start),
      last_statement: program.body.last().map(|s| (s.node_id(), s.span())),
    }
  }

  /// Prepares the comments of the transformed program for codegen.
  pub fn prepare_comments(self, program: &mut Program<'_>) {
    if program.comments.is_empty() {
      return;
    }
    // whether the first statement, with the header comments, was removed
    let orphaned_header_start = self.first_statement_start.filter(|start| {
      // ignoring the statements transforms inserted, which have no span
      program
        .body
        .iter()
        .find(|stmt| stmt.span() != oxc::span::SPAN)
        .is_none_or(|first| first.span().start != *start)
    });

    let mut nodes = LiveNodes::default();
    nodes.visit_program(program);
    let first_statement = program
      .body
      .iter()
      .find(|stmt| stmt.span() != oxc::span::SPAN)
      .map(|stmt| stmt.node_id());

    for comment in program.comments.iter_mut() {
      if comment.is_annotation() {
        continue;
      }
      // Codegen reindents each line of a multi-line block comment, which
      // loses the alignment of JSDoc's `*`s. It prints a single-line block
      // comment as is, like swc did.
      if comment.kind == CommentKind::MultiLineBlock {
        comment.kind = CommentKind::SingleLineBlock;
      }
      if comment
        .node_id
        .get()
        .is_some_and(|id| nodes.ids.contains(&id))
      {
        continue;
      }
      // The node the comment belonged to was removed or replaced. Give the
      // comment to a node at the same position (ex. the variable declaration
      // replacing an import) or, for the file's header, to the new first
      // statement, and for the comments after the last statement, to the end
      // of the program. Like swc, the comments of other removed statements
      // (ex. the JSDoc of an interface) are dropped.
      let owner = if comment.is_leading() {
        if orphaned_header_start == Some(comment.attached_to) {
          // When no statement from the source remains (ex. a module of
          // types emitted as `export {};`), the header goes to the top of
          // the program.
          Some(first_statement.unwrap_or(NodeId::ROOT))
        } else {
          nodes.starts.get(&comment.attached_to).copied()
        }
        .map(|id| (id, CommentPlacement::Leading))
      } else {
        nodes
          .ends
          .get(&comment.attached_to)
          .map(|id| (*id, CommentPlacement::Trailing))
      };
      // Like swc, the comments after the last statement are kept when it's
      // removed (ex. a commented out block after a type alias).
      let owner = owner.or_else(|| {
        let (last_id, last_span) = self.last_statement?;
        (comment.node_id.get() == Some(last_id)
          && comment.placement == CommentPlacement::Trailing
          && comment.span.start >= last_span.end)
          .then_some((NodeId::ROOT, CommentPlacement::Trailing))
      });
      match owner {
        Some((id, placement)) => {
          comment.node_id.set(Some(id));
          comment.placement = placement;
        }
        None => comment.node_id.set(None),
      }
    }

    move_header_above_inserted_statements(
      program,
      self.first_statement_start,
      orphaned_header_start,
    );
  }
}

/// The nodes of the transformed program.
#[derive(Default)]
struct LiveNodes {
  ids: HashSet<NodeId>,
  /// The outermost node starting at each position.
  starts: HashMap<u32, NodeId>,
  /// The outermost node ending at each position.
  ends: HashMap<u32, NodeId>,
}

impl<'a> Visit<'a> for LiveNodes {
  fn enter_node(&mut self, kind: AstKind<'a>) {
    let id = kind.node_id();
    self.ids.insert(id);
    let span = kind.span();
    if !span.is_empty() {
      self.starts.entry(span.start).or_insert(id);
      self.ends.entry(span.end).or_insert(id);
    }
  }
}

/// Moves the file's header comments above the helpers inlined at the start
/// of the program (ex. the decorator helpers), so a license header stays at
/// the top of the file, after any directives.
///
/// The header is the comments before the first statement up to the last
/// one that is legal, belonged to a removed first statement, or is followed
/// by a blank line. The others document the statement and stay with it.
fn move_header_above_inserted_statements(
  program: &mut Program<'_>,
  first_statement_start: Option<u32>,
  orphaned_header_start: Option<u32>,
) {
  // The inlined helpers have no span. Like swc, other inserted statements
  // before them (ex. the JSX runtime's import) stay above the header.
  if !program.body.first().is_some_and(|stmt| {
    stmt.span() == oxc::span::SPAN
      && matches!(stmt, Statement::FunctionDeclaration(_))
  }) {
    return;
  }
  // the start of the first statement, or of the one after it when it was
  // removed
  let Some(next_start) = (match orphaned_header_start {
    Some(_) => program
      .body
      .iter()
      .filter(|stmt| stmt.span() != oxc::span::SPAN)
      .map(|stmt| stmt.span().start)
      .min(),
    None => first_statement_start,
  }) else {
    return;
  };
  let source_text = program.source_text;
  let candidates = program
    .comments
    .iter()
    .enumerate()
    .filter(|(_, comment)| {
      comment.is_leading()
        && !comment.is_annotation()
        && comment.span.end <= next_start
        && (comment.attached_to == next_start
          || Some(comment.attached_to) == orphaned_header_start)
    })
    .map(|(index, _)| index)
    .collect::<Vec<_>>();
  let ends_header = |position: usize| {
    let comment = &program.comments[candidates[position]];
    let following_start = candidates
      .get(position + 1)
      .map_or(next_start, |&index| program.comments[index].span.start);
    comment.is_legal()
      || comment.attached_to != next_start
      || source_text
        .get(comment.span.end as usize..following_start as usize)
        .is_some_and(has_blank_line)
  };
  let Some(last) = (0..candidates.len()).rev().find(|&i| ends_header(i)) else {
    return;
  };
  let first_helper = program.body[0].node_id();
  for &index in &candidates[..=last] {
    let comment = &mut program.comments[index];
    comment.node_id.set(Some(first_helper));
    comment.placement = CommentPlacement::Leading;
  }
}

/// Whether the text between two comments, or a comment and its statement,
/// contains an empty line.
fn has_blank_line(text: &str) -> bool {
  line_starts(text).len() > 2 && text.chars().all(char::is_whitespace)
}
