//go:build !windows

package server

import "os"

func replacePersistenceFile(from, to string) error {
	return os.Rename(from, to)
}

func syncPersistenceDirectory(path string) error {
	directory, err := os.Open(path) // #nosec G304 -- parent of operator-configured persistence path
	if err != nil {
		return err
	}
	defer directory.Close() //nolint:errcheck // read-only directory fd close after Sync
	return directory.Sync()
}
