package csharp

import "testing"

func TestPaths(t *testing.T) {
	for path, want := range map[string]string{
		"api/users/":              "/api/users",
		"/api//{id:length(24)}/x": "/api/{id}/x",
		"/":                       "/",
		"a/{v:regex(^a{{2}}$)}":   "/a/{v}",
	} {
		if got := clean(path); got != want {
			t.Errorf("%s: got %s", path, got)
		}
	}
}
