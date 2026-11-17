// Package assets embeds the files shared by all three implementations:
// the dashboard and the demo site.  They live inside the Python package, and
// the Go build bakes a copy into the binary so it can run from anywhere.
package assets

import "embed"

//go:embed pipernet/web/index.html
var Dashboard []byte

//go:embed pipernet/demo_site
var DemoSite embed.FS

// DemoSiteRoot is the folder inside DemoSite that holds the site's files.
const DemoSiteRoot = "pipernet/demo_site"
