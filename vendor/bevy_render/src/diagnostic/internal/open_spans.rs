/// The recorder interleaves nested spans from independently recording threads.
pub(crate) fn take_last<T>(open: &mut Vec<T>, belongs_to_thread: impl FnMut(&T) -> bool) -> T {
    let index = open
        .iter()
        .rposition(belongs_to_thread)
        .expect("open diagnostic span");
    // Moving the tail into this slot could reverse another thread's open
    // parent and child, pairing a GPU query with the wrong end operation.
    open.remove(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_another_thread_preserves_nested_pass_query_order() {
        // B's inner render pass has an active statistics query. Its outer
        // time span does not. These are the exact open/close operations at
        // which the recorder decides whether to end the query on B's pass.
        let mut open = vec![
            ('A', "time", None),
            ('B', "time", None),
            ('B', "pass", Some(7)),
        ];
        assert_eq!(take_last(&mut open, |s| s.0 == 'A'), ('A', "time", None));
        assert_eq!(take_last(&mut open, |s| s.0 == 'B'), ('B', "pass", Some(7)));
        assert_eq!(take_last(&mut open, |s| s.0 == 'B'), ('B', "time", None));
        assert!(open.is_empty());
    }
}
