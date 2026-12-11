package source

import (
	"reflect"
	"testing"
)

func TestLinks(t *testing.T) {
	for in, want := range map[string]Link{
		" https://github.com/a/b.git ":               {Owner: "a", Repo: "b"},
		"github.com/a/b/":                            {Owner: "a", Repo: "b"},
		"https://github.com/a/b/tree/feat/x":         {Owner: "a", Repo: "b", Ref: "feat/x"},
		"https://github.com/a/b/commit/abcdef1234":   {Owner: "a", Repo: "b", Commit: "abcdef1234"},
		"https://github.com/a/b/pull/12/files?x=1#y": {Owner: "a", Repo: "b", Pull: 12},
		"https://github.com/a/b/releases/tag/v1":     {Owner: "a", Repo: "b", Ref: "v1"},
	} {
		got, err := Parse(in)
		if err != nil || *got != want {
			t.Errorf("%s: got %+v, %v", in, got, err)
		}
	}
}

func TestRejects(t *testing.T) {
	for _, in := range []string{
		"", "hello", "https://gitlab.com/a/b", "https://github.com/a",
		"https://github.com/-a/b", "https://github.com/a/..",
		"https://github.com/a/b/tree/--upload-pack=x", "https://github.com/a/b/commit/zzz",
		"https://github.com/a/b/issues/1", "https://github.com.evil.com/a/b",
		"https://github.com/a/b/pull/0",
	} {
		if l, err := Parse(in); err == nil {
			t.Errorf("%s: accepted as %+v", in, l)
		}
	}
}

func TestMovedFiles(t *testing.T) {
	got := renames("R100\x00a/x.py\x00b/x.py\x00R087\x00old name.py\x00new.py\x00")
	want := map[string]string{"a/x.py": "b/x.py", "old name.py": "new.py"}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("got %v", got)
	}
	if len(renames("")) != 0 {
		t.Error("nothing moved")
	}
}

func TestRefs(t *testing.T) {
	ls := "1\trefs/heads/feat\n2\trefs/heads/feat/x\n3\trefs/tags/v1\n4\trefs/tags/v1^{}\n"
	for wanted, want := range map[string]string{
		"feat/x/src": "refs/heads/feat/x",
		"v1":         "refs/tags/v1",
		"nope":       "",
	} {
		if got := longestRef(ls, wanted); got != want {
			t.Errorf("%s: got %q", wanted, got)
		}
	}
}
