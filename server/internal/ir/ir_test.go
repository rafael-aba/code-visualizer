package ir

import "testing"

func TestHosts(t *testing.T) {
	for url, want := range map[string]string{
		"https://api.stripe.com/v1":    "api.stripe.com",
		"https://me:pw@host.com:80/v1": "host.com:80",
		"{settings.API}/v1":            "settings.API",
		"{url}/v1":                     "",
		`{c["url"]}/v1`:                "",
		"/relative":                    "",
	} {
		if got := (HTTPCall{URL: url}).Host(); got != want {
			t.Errorf("%s: got %s", url, got)
		}
	}
}
