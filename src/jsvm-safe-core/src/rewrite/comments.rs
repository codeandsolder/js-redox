//! Provenance for comments in source-fragment-based semantic rewrites.
//! A copied comment must still share a fragment with its attached token.
use oxc_ast::ast::{Comment, CommentPosition};
use oxc_span::Span;

pub fn has_comment(comments: &[Comment], span: Span) -> bool {
    let index = comments.partition_point(|comment| comment.span.end <= span.start);
    comments
        .get(index)
        .is_some_and(|comment| comment.span.start < span.end)
}

pub fn preserves_comments(span: Span, comments: &[Comment], retained: &mut [Span]) -> bool {
    let index = comments.partition_point(|comment| comment.span.end <= span.start);
    if comments
        .get(index)
        .is_none_or(|comment| comment.span.start >= span.end)
    {
        return true;
    }
    retained.sort_unstable_by_key(|fragment| fragment.start);
    let mut fragments = retained.iter().peekable();
    comments[index..]
        .iter()
        .take_while(|comment| comment.span.start < span.end)
        .all(|comment| {
            while fragments
                .peek()
                .is_some_and(|part| part.end <= comment.span.start)
            {
                fragments.next();
            }
            fragments.peek().is_some_and(|part| {
                part.start <= comment.span.start
                    && part.end >= comment.span.end
                    && match comment.position {
                        CommentPosition::Leading => {
                            part.start <= comment.attached_to && comment.attached_to < part.end
                        }
                        CommentPosition::Trailing => {
                            part.start < comment.attached_to && comment.attached_to <= part.end
                        }
                    }
            })
        })
}
