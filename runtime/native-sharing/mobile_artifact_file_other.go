//go:build !unix

package main

import "os"

func openMobileArtifactFile(root *os.Root, path string) (*os.File, error) {
	return root.Open(path)
}
