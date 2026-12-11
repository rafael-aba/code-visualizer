// Package project knows what is in a checkout: source files, service
// boundaries, and hints about which database engines are in use.
package project

import (
	"cmp"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"unicode/utf8"
)

const maxFile = 2 * 1024 * 1024

var (
	skipDirs = strings.Fields(".git node_modules venv .venv site-packages __pycache__ vendor .tox")
	// code lists the languages that can be charted, by file extension.
	code      = []string{"py", "go", "cs", "rs"}
	manifests = strings.Fields("pyproject.toml requirements.txt setup.py setup.cfg Pipfile go.mod Cargo.toml")
	wanted    = strings.Fields("py go cs rs csproj mod toml ini cfg yml yaml txt env sql")
	testDirs  = strings.Fields("tests test testing __tests__ testdata mock mocks benches")
)

type Project struct {
	// Paths are repo-relative and `/`-separated, in order.
	Paths []string
	files map[string]string
	// serviceDirs holds every directory with a manifest, longest first.
	serviceDirs []string
	// dotnet holds each C# project, longest directory first.
	dotnet   []dotnetProject
	name     string
	services map[string]string
}

type dotnetProject struct {
	dir string
	// service it is part of, or "" when that is unclear or is the root.
	service string
}

// Source returns the contents of a file.
func (p *Project) Source(path string) string { return p.files[path] }

func interesting(name string) bool {
	return slices.Contains(wanted, extension(name)) || strings.HasPrefix(name, ".env") ||
		name == "Pipfile" || strings.HasPrefix(name, "Dockerfile")
}

func extension(p string) string { return p[strings.LastIndexByte(p, '.')+1:] }

// split cuts a path into its directory, "" for the root, and its file name.
func split(p string) (dir, file string) {
	i := strings.LastIndexByte(p, '/')
	return p[:max(i, 0)], p[i+1:]
}

// IsTest reports whether a file is a test, or a stand-in that tests use: not
// part of the service.
func IsTest(p string) bool {
	dir, file := split(p)
	for d := range strings.SplitSeq(dir, "/") {
		// Foo.Tests, Foo.UnitTests: C# test projects
		dotnet := strings.HasSuffix(p, ".cs") && (strings.HasSuffix(d, "Tests") || strings.HasSuffix(d, ".Test"))
		if dotnet || slices.Contains(testDirs, d) {
			return true
		}
	}
	return strings.HasPrefix(file, "test_") || strings.HasSuffix(file, "_test.py") ||
		strings.HasSuffix(file, "_test.go") || file == "conftest.py"
}

// Load reads a checkout.
func Load(root, name string) *Project {
	p := &Project{files: map[string]string{}, name: name, services: map[string]string{}}
	filepath.WalkDir(root, func(at string, e fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if e.IsDir() {
			// `env` is a fine name for a package, unless it is a virtualenv
			_, err := os.Stat(filepath.Join(at, "pyvenv.cfg"))
			if at != root && (slices.Contains(skipDirs, e.Name()) || err == nil) {
				return fs.SkipDir
			}
			return nil
		}
		// Regular files only: a symlink could point out of the checkout.
		if !e.Type().IsRegular() || !interesting(e.Name()) {
			return nil
		}
		if info, err := e.Info(); err != nil || info.Size() > maxFile {
			return nil
		}
		rel, err := filepath.Rel(root, at)
		if err != nil {
			return nil
		}
		if text, err := os.ReadFile(at); err == nil && utf8.Valid(text) {
			p.files[filepath.ToSlash(rel)] = string(text)
		}
		return nil
	})
	for f := range p.files {
		p.Paths = append(p.Paths, f)
	}
	slices.Sort(p.Paths)

	for _, f := range p.Paths {
		dir, file := split(f)
		if !slices.Contains(manifests, file) || IsTest(f) || slices.Contains(p.serviceDirs, dir) {
			continue
		}
		// A manifest only marks a service if there is code under it.
		if slices.ContainsFunc(p.Paths, func(f string) bool {
			return slices.Contains(code, extension(f)) && under(f, dir)
		}) {
			p.serviceDirs = append(p.serviceDirs, dir)
		}
	}
	slices.SortFunc(p.serviceDirs, func(a, b string) int {
		return cmp.Or(cmp.Compare(len(b), len(a)), strings.Compare(a, b))
	})
	p.dotnet = p.dotnetServices()
	return p
}

// ServiceOf names the service a file belongs to: the nearest directory with a
// manifest.
func (p *Project) ServiceOf(path string) string {
	s, ok := p.services[path]
	if !ok {
		s = cmp.Or(p.serviceDir(path), p.name)
		p.services[path] = s
	}
	return s
}

func (p *Project) serviceDir(path string) string {
	switch extension(path) {
	case "cs":
		for _, d := range p.dotnet {
			if under(path, d.dir) {
				return d.service
			}
		}
		return ""
	case "rs":
		// A Rust workspace is one service, however many crates it is split into.
		for _, d := range slices.Backward(p.serviceDirs) {
			if _, ok := p.files[at(d, "Cargo.toml")]; ok && under(path, d) {
				return d
			}
		}
		return ""
	}
	for _, d := range p.serviceDirs {
		if under(path, d) {
			return d
		}
	}
	return ""
}

var projectReference = regexp.MustCompile(`<ProjectReference\s+Include="([^"]+)"`)

// dotnetServices groups C# projects into services. A web project is one; a
// library belongs to the only web project that uses it, or to no service in
// particular.
func (p *Project) dotnetServices() []dotnetProject {
	type info struct {
		web  bool
		refs []string
	}
	projects := map[string]*info{}
	var dirs []string
	// a web project that serves controllers, rather than a tool or a site
	serves := func(dir string) bool {
		for _, f := range p.Paths {
			if !strings.HasSuffix(f, ".cs") || !under(f, dir) {
				continue
			}
			for _, k := range []string{"ControllerBase", ": Controller", "MapControllers", "AddControllers", "AddMvc"} {
				if strings.Contains(p.files[f], k) {
					return true
				}
			}
		}
		return false
	}
	for _, f := range p.Paths {
		if !strings.HasSuffix(f, ".csproj") || IsTest(f) {
			continue
		}
		dir, _ := split(f)
		if projects[dir] == nil {
			projects[dir] = &info{}
			dirs = append(dirs, dir)
		}
		e, text := projects[dir], p.files[f]
		e.web = e.web || strings.Contains(text, "Microsoft.NET.Sdk.Web") && serves(dir)
		for _, m := range projectReference.FindAllStringSubmatch(text, -1) {
			target := strings.Trim(path.Join("/", dir, strings.ReplaceAll(m[1], `\`, "/")), "/")
			to, _ := split(target)
			e.refs = append(e.refs, to)
		}
	}
	var webs []string
	for _, d := range dirs {
		if projects[d].web {
			webs = append(webs, d)
		}
	}
	reaches := func(web, lib string) bool {
		seen, todo := map[string]bool{}, []string{web}
		for len(todo) > 0 {
			d := todo[len(todo)-1]
			todo = todo[:len(todo)-1]
			if d == lib {
				return true
			}
			if e := projects[d]; e != nil && !seen[d] {
				seen[d] = true
				todo = append(todo, e.refs...)
			}
		}
		return false
	}
	var out []dotnetProject
	for _, dir := range dirs {
		var users []string
		for _, w := range webs {
			// the only service there is, or one that uses it
			if len(webs) == 1 || reaches(w, dir) {
				users = append(users, w)
			}
		}
		d := dotnetProject{dir: dir}
		if projects[dir].web {
			d.service = dir
		} else if len(users) == 1 {
			d.service = users[0]
		}
		out = append(out, d)
	}
	slices.SortStableFunc(out, func(a, b dotnetProject) int { return cmp.Compare(len(b.dir), len(a.dir)) })
	return out
}

func at(dir, file string) string {
	if dir == "" {
		return file
	}
	return dir + "/" + file
}

func under(path, dir string) bool {
	return dir == "" || strings.HasPrefix(path, dir) && path[len(dir):] != "" && path[len(dir)] == '/'
}
