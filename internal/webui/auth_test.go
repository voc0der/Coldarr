package webui

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"golang.org/x/oauth2"

	"github.com/vocoder/coldarr/internal/config"
	"github.com/vocoder/coldarr/internal/secrets"
)

func TestCleanReturnTo(t *testing.T) {
	tests := []struct {
		raw  string
		want string
	}{
		{raw: "", want: "/"},
		{raw: "/plan?page=1", want: "/plan?page=1"},
		{raw: "https://evil.example/plan", want: "/"},
		{raw: "//evil.example/plan", want: "/"},
		{raw: "/\\evil.example/plan", want: "/"},
		// http.Redirect's path.Clean would pop the first segment, leading the
		// Location with a later backslash or with a NUL hidden in the fragment.
		{raw: `/x/../\evil.example`, want: "/"},
		{raw: `/#/../\evil.example`, want: "/"},
		{raw: "/#/../\x000", want: "/"},
		{raw: "/auth/login", want: "/"},
		{raw: "/login", want: "/"},
		{raw: "/auth/callback?code=x", want: "/"},
		{raw: "/history%zz", want: "/"},
		{raw: "plan", want: "/"},
		// Logins in flight keep their return path, so it's bounded.
		{raw: "/plan?q=" + strings.Repeat("a", maxReturnTo-len("/plan?q=")), want: "/plan?q=" + strings.Repeat("a", maxReturnTo-len("/plan?q="))},
		{raw: "/plan?q=" + strings.Repeat("a", maxReturnTo+1-len("/plan?q=")), want: "/"},
	}

	for _, tt := range tests {
		name := tt.raw
		if len(name) > 40 {
			name = fmt.Sprintf("%s...(%d bytes)", name[:20], len(name))
		}
		t.Run(name, func(t *testing.T) {
			if got := cleanReturnTo(tt.raw); got != tt.want {
				t.Fatalf("cleanReturnTo(%q) = %q, want %q", tt.raw, got, tt.want)
			}
		})
	}
}

func TestGroupAllowed(t *testing.T) {
	if !groupAllowed([]string{"coldarr", "media"}, "coldarr") {
		t.Fatal("expected required group to be allowed")
	}
	if groupAllowed([]string{"media"}, "coldarr") {
		t.Fatal("expected missing required group to be denied")
	}
	if !groupAllowed(nil, "") {
		t.Fatal("blank required group should allow authenticated users")
	}
}

func TestStringSliceClaim(t *testing.T) {
	for _, claim := range []any{[]any{"coldarr", " media ", ""}, "coldarr, media", "coldarr media", []string{"coldarr", "media"}} {
		if got := stringSliceClaim(claim); len(got) != 2 || got[0] != "coldarr" || got[1] != "media" {
			t.Errorf("stringSliceClaim(%#v) = %#v, want coldarr/media", claim, got)
		}
	}
	if got := stringSliceClaim(42.0); got != nil {
		t.Errorf("stringSliceClaim(42) = %#v, want nothing", got)
	}
}

func TestStringClaim(t *testing.T) {
	for _, tt := range []struct {
		claim any
		want  string
	}{
		{claim: "user-1", want: "user-1"},
		{claim: json.Number("1042"), want: "1042"},
		{claim: 1042.0, want: ""},
		{claim: nil, want: ""},
	} {
		if got := stringClaim(tt.claim); got != tt.want {
			t.Errorf("stringClaim(%#v) = %q, want %q", tt.claim, got, tt.want)
		}
	}
}

func TestEffectiveOIDCConfigEnvOverridesStoredValues(t *testing.T) {
	store, err := secrets.LoadOrCreate(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if err := store.Set(oidcSecretApp, storedOIDCSecret("stored-client", "stored-secret")); err != nil {
		t.Fatal(err)
	}

	s := &Server{
		cfg: &config.Config{Auth: config.AuthConfig{OIDC: config.OIDCAuthConfig{
			Enabled:       true,
			IssuerURL:     "https://stored.example",
			ClientID:      "stored-client",
			RequiredGroup: "coldarr",
			GroupsClaim:   "groups",
			AutoLogin:     true,
		}}},
		connStore: store,
	}

	t.Setenv("COLDARR_OIDC_ISSUER_URL", "https://env.example")
	t.Setenv("COLDARR_OIDC_CLIENT_ID", "env-client")
	t.Setenv("COLDARR_OIDC_CLIENT_SECRET", "env-secret")
	t.Setenv("COLDARR_OIDC_REQUIRED_GROUP", "env-group")
	t.Setenv("COLDARR_OIDC_CLIENT_SECRET_POST", "true")
	t.Setenv("COLDARR_OIDC_AUTO_LOGIN", "false")

	got := s.effectiveOIDCConfig()
	if got.IssuerURL != "https://env.example" || got.ClientID != "env-client" || got.ClientSecret != "env-secret" {
		t.Fatalf("env values did not override stored config: %+v", got)
	}
	if got.RequiredGroup != "env-group" {
		t.Fatalf("RequiredGroup = %q, want env-group", got.RequiredGroup)
	}
	if got.TokenAuthMethod != oidcTokenAuthClientPost {
		t.Fatalf("TokenAuthMethod = %q, want %q", got.TokenAuthMethod, oidcTokenAuthClientPost)
	}
	if got.AutoLogin {
		t.Fatal("COLDARR_OIDC_AUTO_LOGIN=false should override the stored AutoLogin=true")
	}
	if !got.EnvLocked {
		t.Fatal("expected EnvLocked when OIDC env vars are set")
	}
}

func TestOIDCOAuth2AuthStyle(t *testing.T) {
	tests := []struct {
		method string
		want   oauth2.AuthStyle
	}{
		{method: oidcTokenAuthAuto, want: oauth2.AuthStyleAutoDetect},
		{method: oidcTokenAuthClientPost, want: oauth2.AuthStyleInParams},
		{method: oidcTokenAuthClientBasic, want: oauth2.AuthStyleInHeader},
		{method: "", want: oauth2.AuthStyleAutoDetect},
	}

	for _, tt := range tests {
		t.Run(tt.method, func(t *testing.T) {
			if got := oidcOAuth2AuthStyle(tt.method); got != tt.want {
				t.Fatalf("oidcOAuth2AuthStyle(%q) = %v, want %v", tt.method, got, tt.want)
			}
		})
	}
}

func newAuthTestServer(t *testing.T, oidcEnabled bool) *Server {
	t.Helper()
	dir := t.TempDir()
	connStore, err := secrets.LoadOrCreate(dir)
	if err != nil {
		t.Fatalf("secrets.LoadOrCreate: %v", err)
	}
	// History's directory is where every cache an engine keeps goes - in
	// the test's own temp dir, never the package directory.
	cfg := &config.Config{History: config.HistoryConfig{Path: filepath.Join(dir, "history.json")}}
	if oidcEnabled {
		cfg.Auth.OIDC = config.OIDCAuthConfig{
			Enabled:       true,
			IssuerURL:     "https://issuer.example",
			ClientID:      "client",
			RequiredGroup: "coldarr",
			GroupsClaim:   "groups",
		}
		if err := connStore.Set(oidcSecretApp, storedOIDCSecret("client", "secret")); err != nil {
			t.Fatalf("connStore.Set: %v", err)
		}
	}
	srv, err := New(filepath.Join(dir, "coldarr.yaml"), cfg, connStore)
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	return srv
}

func TestResolvePassword(t *testing.T) {
	t.Run("explicit COLDARR_PASSWORD", func(t *testing.T) {
		t.Setenv(passwordEnvVar, "hunter2")
		pw, generated, err := resolvePassword()
		if err != nil {
			t.Fatalf("resolvePassword: %v", err)
		}
		if pw != "hunter2" || generated {
			t.Fatalf("got (%q, %v), want (\"hunter2\", false)", pw, generated)
		}
	})

	t.Run("COLDARR_PASSWORD_FILE overrides COLDARR_PASSWORD", func(t *testing.T) {
		t.Setenv(passwordEnvVar, "hunter2")
		path := filepath.Join(t.TempDir(), "password")
		if err := os.WriteFile(path, []byte("from-file\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		t.Setenv(passwordFileEnvVar, path)
		pw, generated, err := resolvePassword()
		if err != nil {
			t.Fatalf("resolvePassword: %v", err)
		}
		if pw != "from-file" || generated {
			t.Fatalf("got (%q, %v), want (\"from-file\", false)", pw, generated)
		}
	})

	t.Run("COLDARR_PASSWORD_FILE missing errors", func(t *testing.T) {
		t.Setenv(passwordFileEnvVar, filepath.Join(t.TempDir(), "does-not-exist"))
		if _, _, err := resolvePassword(); err == nil {
			t.Fatal("expected an error for a missing COLDARR_PASSWORD_FILE")
		}
	})

	t.Run("COLDARR_PASSWORD_FILE empty errors", func(t *testing.T) {
		path := filepath.Join(t.TempDir(), "password")
		if err := os.WriteFile(path, []byte("  \n"), 0o600); err != nil {
			t.Fatal(err)
		}
		t.Setenv(passwordFileEnvVar, path)
		if _, _, err := resolvePassword(); err == nil {
			t.Fatal("expected an error for an empty COLDARR_PASSWORD_FILE")
		}
	})

	t.Run("neither set generates a 64-character password", func(t *testing.T) {
		pw, generated, err := resolvePassword()
		if err != nil {
			t.Fatalf("resolvePassword: %v", err)
		}
		if !generated {
			t.Fatal("expected generated=true when neither env var is set")
		}
		if len(pw) != 64 {
			t.Fatalf("generated password length = %d, want 64", len(pw))
		}
	})
}

func TestPasswordAuth_FullFlow(t *testing.T) {
	t.Setenv(passwordEnvVar, "correct-horse-battery-staple")
	srv := newAuthTestServer(t, false)
	handler := srv.routes()

	// Unauthenticated request to a protected page redirects to /login.
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/plan", nil)
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusFound || !strings.HasPrefix(rec.Header().Get("Location"), "/login") {
		t.Fatalf("GET /plan unauthenticated = %d %q, want a redirect to /login", rec.Code, rec.Header().Get("Location"))
	}

	// The login page renders the password form, not the OIDC button.
	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodGet, "/login", nil)
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), `name="password"`) {
		t.Fatalf("GET /login did not render a password form: %d %q", rec.Code, rec.Body.String())
	}

	// Wrong password: no session cookie, form re-rendered with an error.
	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodPost, "/login", strings.NewReader("password=nope&return_to=/plan"))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "Incorrect password") {
		t.Fatalf("POST /login with wrong password = %d %q, want the error re-rendered", rec.Code, rec.Body.String())
	}
	if len(rec.Result().Cookies()) != 0 {
		t.Fatal("wrong password should not set a session cookie")
	}

	// Correct password: redirects to return_to and sets a session cookie.
	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodPost, "/login", strings.NewReader("password=correct-horse-battery-staple&return_to=/plan"))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusFound || rec.Header().Get("Location") != "/plan" {
		t.Fatalf("POST /login with correct password = %d %q, want a redirect to /plan", rec.Code, rec.Header().Get("Location"))
	}
	cookies := rec.Result().Cookies()
	if len(cookies) != 1 || cookies[0].Name != authSessionCookie {
		t.Fatalf("expected a %s cookie, got %+v", authSessionCookie, cookies)
	}

	// The session cookie now grants access to the protected page.
	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodGet, "/plan", nil)
	req.AddCookie(cookies[0])
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("GET /plan with session cookie = %d, want 200", rec.Code)
	}
}

func TestPasswordAuth_BypassedWhenOIDCEnabled(t *testing.T) {
	srv := newAuthTestServer(t, true)
	handler := srv.routes()

	if srv.password != "" {
		t.Fatalf("password should never be resolved when OIDC is enabled, got %q", srv.password)
	}

	// The login page shows the OIDC button, not a password form.
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/login", nil)
	handler.ServeHTTP(rec, req)
	if strings.Contains(rec.Body.String(), `name="password"`) {
		t.Fatal("login page should not render a password form when OIDC is enabled")
	}

	// Posting to /login while OIDC is enabled must not grant a session.
	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodPost, "/login", strings.NewReader("password=anything&return_to=/plan"))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	handler.ServeHTTP(rec, req)
	if len(rec.Result().Cookies()) != 0 {
		t.Fatal("POST /login must not create a session while OIDC is enabled")
	}
}

func TestOIDCAutoLoginCommitsLoginPageBeforeStartingAuthorization(t *testing.T) {
	srv := newAuthTestServer(t, true)
	srv.mu.Lock()
	srv.cfg.Auth.OIDC.AutoLogin = true
	srv.mu.Unlock()
	handler := srv.routes()

	// Auto-login must first navigate to a same-origin HTML document. Sending
	// the initial request straight to /auth/login keeps the OIDC callback in
	// the address-bar navigation chain and can make Firefox request Local
	// Network Access permission before it has committed the Coldarr origin.
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/plan?view=ready", nil)
	handler.ServeHTTP(rec, req)

	wantLoginPage := "/login?return_to=%2Fplan%3Fview%3Dready"
	if rec.Code != http.StatusFound || rec.Header().Get("Location") != wantLoginPage {
		t.Fatalf("GET /plan with OIDC auto-login = %d %q, want a redirect to %q", rec.Code, rec.Header().Get("Location"), wantLoginPage)
	}

	// The intermediary must be a committed 200 response, not another HTTP
	// redirect. Its stable marker lets the page start OIDC client-side while
	// retaining the ordinary link as a no-JavaScript fallback.
	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodGet, wantLoginPage, nil)
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("GET auto-login intermediary = %d, want 200", rec.Code)
	}
	if location := rec.Header().Get("Location"); location != "" {
		t.Fatalf("GET auto-login intermediary unexpectedly redirected to %q", location)
	}

	body := rec.Body.String()
	wantOIDCLogin := `/auth/login?return_to=%2Fplan%3Fview%3Dready`
	if !strings.Contains(body, `id="oidc-login"`) {
		t.Fatal("auto-login intermediary did not render the OIDC fallback link")
	}
	if !strings.Contains(body, `data-auto-login`) {
		t.Fatal("auto-login intermediary did not mark the OIDC link for automatic navigation")
	}
	if !strings.Contains(body, `href="`+wantOIDCLogin+`"`) {
		t.Fatalf("auto-login intermediary did not preserve return_to in OIDC URL %q", wantOIDCLogin)
	}
	if !strings.Contains(body, `<script src="/static/oidc-autologin.js" defer></script>`) {
		t.Fatal("auto-login intermediary did not load the deferred OIDC navigation script")
	}

	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodGet, "/static/oidc-autologin.js", nil)
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("GET OIDC auto-login script = %d, want 200", rec.Code)
	}
	if script := rec.Body.String(); !strings.Contains(script, `#oidc-login[data-auto-login]`) || !strings.Contains(script, `window.location.replace(login.href)`) {
		t.Fatal("OIDC auto-login script did not navigate the marked fallback link with location.replace")
	}

	// The splash shows the logo while it hands over to the provider, before
	// any session exists, so the image it names must be public.
	const logo = "/static/icon-192.png"
	if !strings.Contains(body, `src="`+logo+`"`) {
		t.Fatalf("auto-login intermediary does not show the logo %s", logo)
	}
	rec = httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, logo, nil))
	if rec.Code != http.StatusOK || rec.Header().Get("Content-Type") != "image/png" {
		t.Fatalf("GET %s without a session = %d %q, want 200 image/png", logo, rec.Code, rec.Header().Get("Content-Type"))
	}
}

func TestOIDCAutoLoginStartsFromADirectLoginVisit(t *testing.T) {
	srv := newAuthTestServer(t, true)
	srv.mu.Lock()
	srv.cfg.Auth.OIDC.AutoLogin = true
	srv.mu.Unlock()
	handler := srv.routes()

	// A bookmark, an installed app's start URL, or a hand-typed /login never
	// passed through the middleware's redirect - auto-login still has to
	// start from there.
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/login", nil)
	handler.ServeHTTP(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("GET /login = %d, want 200", rec.Code)
	}
	body := rec.Body.String()
	if !strings.Contains(body, `data-auto-login`) || !strings.Contains(body, `/static/oidc-autologin.js`) {
		t.Fatal("GET /login with auto-login configured did not start OIDC")
	}
	if !strings.Contains(body, `href="/auth/login?return_to=%2F"`) {
		t.Fatal("GET /login did not default return_to to /")
	}
}

func TestOIDCSignedOutLoginPageDoesNotAutoStart(t *testing.T) {
	srv := newAuthTestServer(t, true)
	srv.mu.Lock()
	srv.cfg.Auth.OIDC.AutoLogin = true
	srv.mu.Unlock()
	handler := srv.routes()

	// Signing out must land on a login page that stays manual even with
	// auto-login configured, or the provider's still-live session would sign
	// the user straight back in.
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/auth/logout", nil)
	handler.ServeHTTP(rec, req)
	location := rec.Header().Get("Location")
	if rec.Code != http.StatusFound || location != "/login?signed_out=1" {
		t.Fatalf("GET /auth/logout = %d %q, want a redirect to /login?signed_out=1", rec.Code, location)
	}

	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodGet, location, nil)
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("GET %s = %d, want 200", location, rec.Code)
	}
	body := rec.Body.String()
	if !strings.Contains(body, `href="/auth/login?return_to=%2F"`) {
		t.Fatal("signed-out login page did not render the manual OIDC link")
	}
	if strings.Contains(body, `data-auto-login`) {
		t.Fatal("signed-out login page must not automatically start OIDC")
	}
	if strings.Contains(body, `/static/oidc-autologin.js`) {
		t.Fatal("signed-out login page must not load the auto-login script")
	}
	if !strings.Contains(body, "signed out") {
		t.Fatal("signed-out login page did not say the user was signed out")
	}
}

func TestOIDCLoginPageDoesNotAutoStartWhenAutoLoginDisabled(t *testing.T) {
	srv := newAuthTestServer(t, true)
	handler := srv.routes()

	for _, target := range []string{"/login?return_to=%2Fplan", "/login?auto=1&return_to=%2Fplan"} {
		rec := httptest.NewRecorder()
		req := httptest.NewRequest(http.MethodGet, target, nil)
		handler.ServeHTTP(rec, req)

		if rec.Code != http.StatusOK {
			t.Fatalf("GET %s = %d, want 200", target, rec.Code)
		}
		body := rec.Body.String()
		if !strings.Contains(body, `href="/auth/login?return_to=%2Fplan"`) {
			t.Fatalf("GET %s did not render the manual OIDC link", target)
		}
		if strings.Contains(body, `data-auto-login`) || strings.Contains(body, `/static/oidc-autologin.js`) {
			t.Fatalf("GET %s started OIDC although auto-login is disabled", target)
		}
	}
}

func TestLoginPageShowsNoAppNavigation(t *testing.T) {
	for _, oidcEnabled := range []bool{false, true} {
		t.Setenv(passwordEnvVar, "pw")
		srv := newAuthTestServer(t, oidcEnabled)
		handler := srv.routes()

		rec := httptest.NewRecorder()
		req := httptest.NewRequest(http.MethodGet, "/login", nil)
		handler.ServeHTTP(rec, req)
		if rec.Code != http.StatusOK {
			t.Fatalf("GET /login (oidc=%v) = %d, want 200", oidcEnabled, rec.Code)
		}
		body := rec.Body.String()
		for _, appOnly := range []string{"<nav", `href="/plan"`, `href="/history"`, `href="/settings"`} {
			if strings.Contains(body, appOnly) {
				t.Fatalf("GET /login (oidc=%v) rendered app navigation %q before sign-in", oidcEnabled, appOnly)
			}
		}
	}
}

func TestUnauthenticatedHtmxRequestRedirectsWholePage(t *testing.T) {
	for _, oidcEnabled := range []bool{false, true} {
		t.Setenv(passwordEnvVar, "pw")
		srv := newAuthTestServer(t, oidcEnabled)
		handler := srv.routes()

		// A status poll whose session expired must not follow a redirect
		// inside its XHR and swap the login page into the plan page. It gets
		// HX-Redirect to the login page instead, returning to the page that
		// was polling - not to the partial.
		rec := httptest.NewRecorder()
		req := httptest.NewRequest(http.MethodGet, "/plan/apply/status/partial", nil)
		req.Header.Set("HX-Request", "true")
		req.Header.Set("HX-Current-URL", "https://coldarr.example/plan?view=ready")
		handler.ServeHTTP(rec, req)

		want := "/login?return_to=%2Fplan%3Fview%3Dready"
		if got := rec.Header().Get("HX-Redirect"); got != want {
			t.Fatalf("htmx poll without session (oidc=%v): HX-Redirect = %q, want %q", oidcEnabled, got, want)
		}
		if rec.Code != http.StatusUnauthorized || rec.Header().Get("Location") != "" {
			t.Fatalf("htmx poll without session (oidc=%v) = %d Location %q, want a bare 401", oidcEnabled, rec.Code, rec.Header().Get("Location"))
		}

		// An htmx POST gets the same, and a missing HX-Current-URL falls back
		// to the dashboard.
		rec = httptest.NewRecorder()
		req = httptest.NewRequest(http.MethodPost, "/settings/notifications/test", nil)
		req.Header.Set("HX-Request", "true")
		handler.ServeHTTP(rec, req)
		if got := rec.Header().Get("HX-Redirect"); got != "/login?return_to=%2F" {
			t.Fatalf("htmx POST without session (oidc=%v): HX-Redirect = %q, want /login?return_to=%%2F", oidcEnabled, got)
		}
	}
}

// passwordSession signs in through the password form and returns the
// session cookie it was given.
func passwordSession(t *testing.T, handler http.Handler) *http.Cookie {
	t.Helper()
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodPost, "/login", strings.NewReader("password=pw&return_to=/"))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	handler.ServeHTTP(rec, req)
	for _, c := range rec.Result().Cookies() {
		if c.Name == authSessionCookie {
			return c
		}
	}
	t.Fatalf("POST /login gave no session cookie: %d %q", rec.Code, rec.Body.String())
	return nil
}

// TestSessionCookie_HostPrefixedOverHTTPS: over HTTPS - to Coldarr itself,
// or by a trusted proxy's account - the session cookie is __Host-prefixed,
// which a sibling subdomain can't set, and the unprefixed name a sibling
// could set doesn't count there.
func TestSessionCookie_HostPrefixedOverHTTPS(t *testing.T) {
	t.Setenv(passwordEnvVar, "pw")
	srv := newAuthTestServer(t, false)
	proxies, err := parseTrustedReverseProxyCIDRs("10.0.0.0/8")
	if err != nil {
		t.Fatal(err)
	}
	handler := trustedReverseProxyMiddleware(srv.routes(), proxies)
	const prefixed = "__Host-" + authSessionCookie

	for name, newRequest := range map[string]func(method, target string) *http.Request{
		"direct TLS": func(method, target string) *http.Request {
			return httptest.NewRequest(method, "https://coldarr.example"+target, strings.NewReader("password=pw&return_to=/plan"))
		},
		"trusted proxy": func(method, target string) *http.Request {
			r := httptest.NewRequest(method, "http://coldarr.example"+target, strings.NewReader("password=pw&return_to=/plan"))
			r.RemoteAddr = "10.0.0.2:4711"
			r.Header.Set("X-Forwarded-Proto", "https")
			return r
		},
	} {
		t.Run(name, func(t *testing.T) {
			rec := httptest.NewRecorder()
			req := newRequest(http.MethodPost, "/login")
			req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
			handler.ServeHTTP(rec, req)
			cookie := responseCookie(rec, prefixed)
			if rec.Code != http.StatusFound || cookie == nil || !cookie.Secure || !cookie.HttpOnly || cookie.Path != "/" || cookie.Domain != "" {
				t.Fatalf("POST /login = %d with cookies %+v, want a Secure, host-only %s for the whole site", rec.Code, rec.Result().Cookies(), prefixed)
			}

			rec = httptest.NewRecorder()
			req = newRequest(http.MethodGet, "/plan")
			req.AddCookie(cookie)
			handler.ServeHTTP(rec, req)
			if rec.Code != http.StatusOK {
				t.Fatalf("GET /plan with %s = %d, want 200", prefixed, rec.Code)
			}

			rec = httptest.NewRecorder()
			req = newRequest(http.MethodGet, "/plan")
			req.Header.Set("Cookie", authSessionCookie+"="+cookie.Value)
			handler.ServeHTTP(rec, req)
			if rec.Code != http.StatusFound || !strings.HasPrefix(rec.Header().Get("Location"), "/login") {
				t.Fatalf("GET /plan with the session under the unprefixed name = %d, want sent to /login", rec.Code)
			}

			rec = httptest.NewRecorder()
			req = newRequest(http.MethodGet, "/auth/logout")
			req.AddCookie(cookie)
			handler.ServeHTTP(rec, req)
			if cleared := responseCookie(rec, prefixed); cleared == nil || cleared.MaxAge >= 0 || !cleared.Secure {
				t.Fatalf("logout cookies = %+v, want %s expired", rec.Result().Cookies(), prefixed)
			}
			srv.authMu.Lock()
			_, live := srv.authSessions[cookie.Value]
			srv.authMu.Unlock()
			if live {
				t.Fatal("logout over HTTPS left the session behind")
			}
		})
	}
}

// TestLogout_EndsTheSessionServerSide: logging out deletes the session
// itself, not just the browser's cookie, so a copy of the cookie stops
// working too.
func TestLogout_EndsTheSessionServerSide(t *testing.T) {
	t.Setenv(passwordEnvVar, "pw")
	srv := newAuthTestServer(t, false)
	handler := srv.routes()
	cookie := passwordSession(t, handler)

	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/auth/logout", nil)
	req.AddCookie(cookie)
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusFound || rec.Header().Get("Location") != "/login?signed_out=1" {
		t.Fatalf("GET /auth/logout = %d %q, want a redirect to the signed-out login page", rec.Code, rec.Header().Get("Location"))
	}
	cleared := rec.Result().Cookies()
	if len(cleared) != 1 || cleared[0].Name != authSessionCookie || cleared[0].MaxAge >= 0 {
		t.Fatalf("logout cookies = %+v, want the session cookie expired", cleared)
	}

	rec = httptest.NewRecorder()
	req = httptest.NewRequest(http.MethodGet, "/plan", nil)
	req.AddCookie(cookie)
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusFound || !strings.HasPrefix(rec.Header().Get("Location"), "/login") {
		t.Fatalf("GET /plan with the logged-out cookie = %d %q, want a redirect to /login", rec.Code, rec.Header().Get("Location"))
	}
}

func TestExpiredSessionIsDroppedAndSentToLogin(t *testing.T) {
	t.Setenv(passwordEnvVar, "pw")
	srv := newAuthTestServer(t, false)
	srv.authSessions["stale"] = authSession{UserName: "admin", Expires: time.Now().Add(-time.Minute)}
	handler := srv.routes()

	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/history", nil)
	req.Header.Set("Cookie", authSessionCookie+"=stale")
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusFound || rec.Header().Get("Location") != "/login?return_to=%2Fhistory" {
		t.Fatalf("GET /history with an expired session = %d %q, want a redirect to /login", rec.Code, rec.Header().Get("Location"))
	}
	srv.authMu.Lock()
	defer srv.authMu.Unlock()
	if _, ok := srv.authSessions["stale"]; ok {
		t.Fatal("an expired session should be deleted when it's next presented")
	}
}

func TestLoginPage_AlreadySignedInGoesStraightThrough(t *testing.T) {
	t.Setenv(passwordEnvVar, "pw")
	handler := newAuthTestServer(t, false).routes()
	cookie := passwordSession(t, handler)

	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/login?return_to=%2Fhistory", nil)
	req.AddCookie(cookie)
	handler.ServeHTTP(rec, req)
	if rec.Code != http.StatusFound || rec.Header().Get("Location") != "/history" {
		t.Fatalf("GET /login while signed in = %d %q, want a redirect to /history", rec.Code, rec.Header().Get("Location"))
	}
}

// TestUnauthenticatedFormPostIsRefusedNotRedirected: a plain (non-htmx)
// POST without a session can't be replayed after a login redirect, so it's
// refused outright rather than bounced to a login page that would drop it.
func TestUnauthenticatedFormPostIsRefusedNotRedirected(t *testing.T) {
	t.Setenv(passwordEnvVar, "pw")
	handler := newAuthTestServer(t, false).routes()

	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequest(http.MethodPost, "/plan/apply", nil))
	if rec.Code != http.StatusUnauthorized || rec.Header().Get("Location") != "" {
		t.Fatalf("POST /plan/apply without a session = %d %q, want a bare 401", rec.Code, rec.Header().Get("Location"))
	}

	// Static assets and the health check stay public.
	for _, target := range []string{"/static/style.css", "/healthz"} {
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, target, nil))
		if rec.Code != http.StatusOK {
			t.Errorf("GET %s without a session = %d, want 200", target, rec.Code)
		}
	}
}

// TestAuthState_ExpiredEntriesAreRefusedAndSwept: a login state past its
// TTL can't finish a login, and expired sessions and login states are swept
// whenever a new one is stored, so abandoned logins don't pile up.
func TestAuthState_ExpiredEntriesAreRefusedAndSwept(t *testing.T) {
	t.Setenv(passwordEnvVar, "pw")
	srv := newAuthTestServer(t, false)
	past := time.Now().Add(-time.Minute)
	srv.oidcStates["abandoned"] = oidcLoginState{Expires: past}
	srv.oidcStates["too-slow"] = oidcLoginState{Expires: past}
	srv.authSessions["old"] = authSession{Expires: past}

	if _, ok := srv.consumeOIDCState("too-slow", "browser"); ok {
		t.Error("an expired login state must not complete a login")
	}
	if _, ok := srv.consumeOIDCState("", "browser"); ok {
		t.Error("a callback without a state must not complete a login")
	}

	srv.storeOIDCState("fresh", oidcLoginState{Expires: time.Now().Add(oidcStateTTL)})
	srv.authMu.Lock()
	defer srv.authMu.Unlock()
	if _, ok := srv.oidcStates["abandoned"]; ok {
		t.Error("an abandoned login state should be swept")
	}
	if _, ok := srv.authSessions["old"]; ok {
		t.Error("an expired session should be swept")
	}
	if _, ok := srv.oidcStates["fresh"]; !ok {
		t.Error("the new login state should be stored")
	}
}
