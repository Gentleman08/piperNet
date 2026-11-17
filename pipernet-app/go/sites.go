package main

// Decentralised web hosting.
//
// A site is a set of files stored with putFile plus an index mapping paths to
// links.  A signed name record in the DHT points a human name at the index:
// name -> index link -> file links -> blocks.
//
// Names are first-come: only the key that registered a name can repoint it.

import (
	"encoding/json"
	"fmt"
	"regexp"
	"sort"
	"strings"
)

var siteNameRE = regexp.MustCompile(`^[a-z0-9][a-z0-9-]{0,62}$`)

type siteIndex struct {
	V     int               `json:"v"`
	Name  string            `json:"name"`
	Files map[string]string `json:"files"`
}

type SiteInfo struct {
	Name   string   `json:"name"`
	Link   string   `json:"link"`
	Files  []string `json:"files"`
	Size   int      `json:"size"`
	Stored int      `json:"stored"`
	Blocks []string `json:"-"`
}

func cleanPath(path string) (string, error) {
	var parts []string
	for _, p := range strings.Split(strings.ReplaceAll(path, `\`, "/"), "/") {
		switch p {
		case "", ".":
		case "..":
			return "", fmt.Errorf("%w: path may not contain '..'", ErrBad)
		default:
			parts = append(parts, p)
		}
	}
	return strings.Join(parts, "/"), nil
}

func publishSite(node *Node, name string, content map[string][]byte) (SiteInfo, error) {
	name = strings.ToLower(name)
	if !siteNameRE.MatchString(name) {
		return SiteInfo{}, fmt.Errorf("%w: site names use a-z, 0-9 and '-', up to 63 characters", ErrBad)
	}
	if len(content) == 0 {
		return SiteInfo{}, fmt.Errorf("%w: a site needs at least one file", ErrBad)
	}
	info := SiteInfo{Name: name, Files: []string{}, Blocks: []string{}}
	index := siteIndex{V: 1, Name: name, Files: map[string]string{}}
	for path, data := range content {
		clean, err := cleanPath(path)
		if err != nil {
			return info, err
		}
		f, err := putFile(node, path, data)
		if err != nil {
			return info, err
		}
		index.Files[clean] = f.Link
		info.Files = append(info.Files, clean)
		info.Blocks = append(info.Blocks, f.Blocks...)
		info.Size += f.Size
		info.Stored += f.Stored
	}
	sort.Strings(info.Files)
	raw, _ := json.Marshal(index)
	f, err := putFile(node, "site.json", raw)
	if err != nil {
		return info, err
	}
	if err := node.putRecord(nameKey(name), makeName(node.identity, name, f.Link)); err != nil {
		return info, err
	}
	info.Link = f.Link
	info.Stored += f.Stored
	info.Blocks = append(info.Blocks, f.Blocks...)
	return info, nil
}

func resolveSite(node *Node, name string) (string, error) {
	rec, err := node.getRecord(nameKey(name))
	if err != nil {
		return "", fmt.Errorf("%w: no site named '%s'", ErrNotFound, name)
	}
	return rec.Target, nil
}

func loadIndex(node *Node, link string) (map[string]string, error) {
	_, data, err := getFile(node, link)
	if err != nil {
		return nil, err
	}
	var index siteIndex
	if json.Unmarshal(data, &index) != nil || index.Files == nil {
		return nil, fmt.Errorf("%w: site index is unreadable", ErrBad)
	}
	return index.Files, nil
}

func fetchSiteFile(node *Node, index map[string]string, path string) ([]byte, error) {
	path, err := cleanPath(path)
	if err != nil {
		return nil, err
	}
	if path == "" {
		path = "index.html"
	}
	if _, ok := index[path]; !ok {
		if _, ok := index[path+"/index.html"]; ok {
			path += "/index.html"
		}
	}
	link, ok := index[path]
	if !ok {
		return nil, fmt.Errorf("%w: '%s' is not part of this site", ErrNotFound, path)
	}
	_, data, err := getFile(node, link)
	return data, err
}
