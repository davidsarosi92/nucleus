// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"bytes"
	"crypto/hmac"
	"crypto/pbkdf2"
	"crypto/rand"
	"crypto/sha256"
	"crypto/sha512"
	"crypto/x509"
	"encoding/base64"
	"strconv"
	"strings"
)

// maxIterations bounds the key derivation a server may ask for: about a
// second's work.  Else it could hold the client in it.
const maxIterations = 1_000_000

// scram is the client's side of a SCRAM-SHA-256 exchange (RFC 5802, RFC
// 7677).  Over TLS it is bound to the session (SCRAM-SHA-256-PLUS) when the
// server offers it; else it says it could have been ("y"), so that an offer
// stripped on the way is caught.
type scram struct {
	password  string
	nonce     string
	gs2       string
	binding   []byte
	auth      []byte
	serverKey []byte
	verified  bool
}

func newScram(password string, binding []byte, offered bool) *scram {
	var b [18]byte
	rand.Read(b[:])
	s := &scram{password: password, nonce: base64.StdEncoding.EncodeToString(b[:]), gs2: "n,,"}
	if binding != nil {
		if offered {
			s.gs2, s.binding = "p=tls-server-end-point,,", binding
		} else {
			s.gs2 = "y,,"
		}
	}
	return s
}

func (s *scram) bare() string  { return "n=,r=" + s.nonce }
func (s *scram) first() string { return s.gs2 + s.bare() }

func errScram() error { return failure("08P01", "malformed SCRAM message") }

// respond answers the server's first message with the proof.
func (s *scram) respond(serverFirst string) (string, error) {
	attrs := map[string]string{}
	for _, p := range strings.Split(serverFirst, ",") {
		k, v, _ := strings.Cut(p, "=")
		attrs[k] = v
	}
	nonce := attrs["r"]
	salt, err := base64.StdEncoding.DecodeString(attrs["s"])
	iterations, err2 := strconv.Atoi(attrs["i"])
	if err != nil || err2 != nil || s.auth != nil ||
		!strings.HasPrefix(nonce, s.nonce) || len(nonce) == len(s.nonce) ||
		iterations < 1 || iterations > maxIterations {
		return "", errScram()
	}
	salted, err := pbkdf2.Key(sha256.New, s.password, salt, iterations, sha256.Size)
	if err != nil {
		return "", &Error{Code: "28000", Message: "the password's key: " + err.Error(), cause: err}
	}
	clientKey := hmac256(salted, []byte("Client Key"))
	stored := sha256.Sum256(clientKey)
	s.serverKey = hmac256(salted, []byte("Server Key"))
	withoutProof := "c=" + base64.StdEncoding.EncodeToString(append([]byte(s.gs2), s.binding...)) + ",r=" + nonce
	s.auth = []byte(s.bare() + "," + serverFirst + "," + withoutProof)
	proof := hmac256(stored[:], s.auth)
	for i := range proof {
		proof[i] ^= clientKey[i]
	}
	return withoutProof + ",p=" + base64.StdEncoding.EncodeToString(proof), nil
}

// verify checks the server's proof that it knows the password's verifier.
func (s *scram) verify(serverFinal string) error {
	if s.serverKey == nil {
		return errScram()
	}
	got, err := base64.StdEncoding.DecodeString(strings.TrimPrefix(serverFinal, "v="))
	if err != nil || !hmac.Equal(got, hmac256(s.serverKey, s.auth)) {
		return failure("28000", "the server could not prove it knows the password")
	}
	s.verified = true
	return nil
}

func hmac256(key []byte, parts ...[]byte) []byte {
	h := hmac.New(sha256.New, key)
	h.Write(bytes.Join(parts, nil))
	return h.Sum(nil)
}

// serverEndPoint is RFC 5929's tls-server-end-point: the certificate hashed
// by its signature's hash (SHA-256 for MD5 and SHA-1); nil for a signature
// that names none (RSASSA-PSS, Ed25519), as the server has it.
func serverEndPoint(cert *x509.Certificate) []byte {
	switch cert.SignatureAlgorithm {
	case x509.MD5WithRSA, x509.SHA1WithRSA, x509.ECDSAWithSHA1, x509.SHA256WithRSA, x509.ECDSAWithSHA256:
		h := sha256.Sum256(cert.Raw)
		return h[:]
	case x509.SHA384WithRSA, x509.ECDSAWithSHA384:
		h := sha512.Sum384(cert.Raw)
		return h[:]
	case x509.SHA512WithRSA, x509.ECDSAWithSHA512:
		h := sha512.Sum512(cert.Raw)
		return h[:]
	}
	return nil
}
