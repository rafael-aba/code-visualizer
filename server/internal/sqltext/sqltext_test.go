package sqltext

import (
	"slices"
	"testing"
)

func TestTables(t *testing.T) {
	for sql, want := range map[string][]string{
		"SELECT * FROM users WHERE id = $1":                                   {"users:read"},
		"INSERT INTO app.users (a) VALUES (%s)":                               {"app.users:write"},
		"UPDATE \"Users\" SET a = 1":                                          {"Users:write"},
		"DELETE FROM users":                                                   {"users:write"},
		"SELECT 1 FROM a x, b AS y LEFT JOIN c ON c.id = x.id":                {"a:read", "b:read", "c:read"},
		"WITH x AS (SELECT * FROM a) SELECT * FROM x":                         {"a:read"},
		"SELECT EXTRACT(YEAR FROM created) FROM a":                            {"a:read"},
		"SELECT * FROM generate_series(1, 2)":                                 nil,
		"SELECT * FROM (SELECT * FROM b) q":                                   {"b:read"},
		"SELECT * FROM a FOR UPDATE SKIP LOCKED":                              {"a:read"},
		"INSERT INTO a (x) VALUES (1) ON CONFLICT (x) DO UPDATE SET x = 2":    {"a:write"},
		"SELECT 'copied FROM nowhere' FROM a":                                 {"a:read"},
		"SELECT * FROM {prefix}_users":                                        {"{prefix}:read"},
		"SELECT * FROM {a[{b}]} x JOIN c ON 1=1":                              {"{a[{b}]}:read", "c:read"},
		"SELECT * FROM @Ids i JOIN #Temp t ON 1=1 JOIN [dbo].[User] u ON 1=1": {"dbo.User:read"},
		"UPDATE U SET a = 1 FROM [Users] U WHERE 1=1":                         {"Users:write", "Users:read"},
		"DELETE d FROM Device AS d INNER JOIN Other o ON 1=1":                 {"Device:write", "Device:read", "Other:read"},
	} {
		var got []string
		for _, u := range Tables(sql) {
			got = append(got, u.Table+":"+string(u.Op))
		}
		if !slices.Equal(got, want) {
			t.Errorf("%s\n got %v\nwant %v", sql, got, want)
		}
	}
}

func TestLooksLike(t *testing.T) {
	for s, want := range map[string]bool{
		"  select 1":          true,
		"Select":              false,
		"Update your profile": false,
		"Delete failed":       false,
		"hello":               false,
	} {
		if LooksLike(s) != want {
			t.Errorf("%q: want %v", s, want)
		}
	}
}
