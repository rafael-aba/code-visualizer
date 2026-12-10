//! Shared by the tests: analyzes files given as text.

use crate::ir::Program;
use crate::project::Project;

pub fn read(files: &[(&str, &str)]) -> (Project, Program) {
    let dir = tempfile::tempdir().unwrap();
    for (p, s) in files {
        let path = dir.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, s).unwrap();
    }
    let project = Project::load(dir.path(), "repo");
    let mut p = Program::default();
    crate::lang::python::analyze(&project, &mut p);
    (project, p)
}
