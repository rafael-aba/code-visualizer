package syntax

import "strings"

var generic = map[string]bool{}

func init() {
	for m := range strings.FieldsSeq(`
		get set add update delete remove list all first filter save find execute run close open read
		write send append extend pop keys values items copy dict json format join split strip encode
		decode start stop commit rollback refresh count index insert sort exists query connect
		disconnect info debug error warning exception log process handle validate replace clear flush
		submit result wait string marshal unmarshal reset create print printf println`) {
		generic[m] = true
	}
}

// Generic reports whether a method name is too common to guess a target from
// the name alone.
func Generic(method string) bool { return generic[method] }
