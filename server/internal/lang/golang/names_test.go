package golang

import "testing"

func TestGormNames(t *testing.T) {
	for name, want := range map[string]string{
		"User":       "users",
		"UserAPIKey": "user_api_keys",
		"Category":   "categories",
		"Status":     "statuses",
		"Day":        "days",
		"Person":     "people",
		"HTTPLog":    "http_logs",
		"SalesInfo":  "sales_infos",
	} {
		if got := plural(snake(name)); got != want {
			t.Errorf("%s: got %s", name, got)
		}
	}
}

func TestImportNames(t *testing.T) {
	for path, want := range map[string]string{
		"github.com/a/b/v2":         "b",
		"gopkg.in/yaml.v3":          "yaml",
		"github.com/redis/go-redis": "redis",
		"github.com/a/some-lib":     "some_lib",
		"v2":                        "v2",
	} {
		if got := defaultName(path); got != want {
			t.Errorf("%s: got %s", path, got)
		}
	}
}
