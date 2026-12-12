use super::*;

#[test]
fn rekey_exact_path_has_no_trailing_slash() {
    let mut st = State::default();
    let from = PathBuf::from("/s/state.pbtxt.tmp");
    let to = PathBuf::from("/s/state.pbtxt");
    let i = st.ino(Node::Path(from.clone()));
    let child = st.ino(Node::Path(PathBuf::from("/s/dir/x")));
    st.rekey(&from, &to);
    assert_eq!(st.by_ino[&i], Node::Path(to.clone()));
    assert_eq!(st.by_node[&Node::Path(to)], i);
    st.rekey(Path::new("/s/dir"), Path::new("/s/moved"));
    assert_eq!(st.by_ino[&child], Node::Path(PathBuf::from("/s/moved/x")));
}

#[test]
fn retarget_points_inode_at_shared_node() {
    let mut st = State::default();
    let tmp = Node::Path(PathBuf::from("/s/settings.json.tmp"));
    let i = st.ino(tmp.clone());
    st.retarget(&tmp, Node::Shared("settings.json", Kind::Json));
    assert_eq!(st.by_ino[&i], Node::Shared("settings.json", Kind::Json));
    assert!(!st.by_node.contains_key(&tmp));
}
