use super::*;

fn path(p: &str) -> Node {
    Node::Path(PathBuf::from(p))
}

#[test]
fn rekey_exact_path_has_no_trailing_slash() {
    let mut st = State::default();
    let i = st.ino(path("/s/state.pbtxt.tmp"));
    let child = st.ino(path("/s/dir/x"));
    st.rekey(
        Path::new("/s/state.pbtxt.tmp"),
        Path::new("/s/state.pbtxt"),
        false,
    );
    assert_eq!(st.by_ino[&i], path("/s/state.pbtxt"));
    assert_eq!(st.by_node[&path("/s/state.pbtxt")], i);
    st.rekey(Path::new("/s/dir"), Path::new("/s/moved"), false);
    assert_eq!(st.by_ino[&child], path("/s/moved/x"));
}

#[test]
fn rekey_over_existing_detaches_the_replaced_inode() {
    let mut st = State::default();
    let old = st.ino(path("/s/token"));
    let tmp = st.ino(path("/s/token.tmp"));
    st.rekey(Path::new("/s/token.tmp"), Path::new("/s/token"), false);
    assert!(!st.by_ino.contains_key(&old));
    assert_eq!(st.by_node[&path("/s/token")], tmp);
    let again = st.ino(path("/s/token.tmp2"));
    st.rekey(Path::new("/s/token"), Path::new("/s/token.bak"), false);
    assert_eq!(st.by_node[&path("/s/token.bak")], tmp);
    assert_eq!(
        st.by_ino
            .values()
            .filter(|n| **n == path("/s/token.bak"))
            .count(),
        1
    );
    assert_eq!(st.by_ino[&again], path("/s/token.tmp2"));
}

#[test]
fn rekey_exchange_swaps_both_trees() {
    let mut st = State::default();
    let a = st.ino(path("/s/a"));
    let a_child = st.ino(path("/s/a/x"));
    let b = st.ino(path("/s/b"));
    st.rekey(Path::new("/s/a"), Path::new("/s/b"), true);
    assert_eq!(st.by_ino[&a], path("/s/b"));
    assert_eq!(st.by_ino[&a_child], path("/s/b/x"));
    assert_eq!(st.by_ino[&b], path("/s/a"));
    assert_eq!(st.by_node[&path("/s/a")], b);
    assert_eq!(st.by_node[&path("/s/b")], a);
}

#[test]
fn retarget_points_inode_at_shared_node() {
    let mut st = State::default();
    let tmp = path("/s/settings.json.tmp");
    let i = st.ino(tmp.clone());
    let shared = Node::Shared("settings.json", Kind::Json);
    let old = st.ino(shared.clone());
    st.retarget(&tmp, shared.clone());
    assert_eq!(st.by_ino[&i], shared);
    assert!(!st.by_node.contains_key(&tmp));
    assert_eq!(st.by_ino[&old], shared);
    assert_eq!(st.by_node[&shared], i);
}

#[test]
fn access_flags_are_decoded() {
    let a = Access::of(libc::O_WRONLY | libc::O_APPEND);
    assert!(!a.readable && a.append && !a.trunc);
    let b = Access::of(libc::O_RDWR | libc::O_TRUNC);
    assert!(b.readable && b.trunc && !b.append);
}
