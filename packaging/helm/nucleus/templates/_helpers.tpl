{{/*
SPDX-FileCopyrightText: 2026 Dávid Sárosi
SPDX-License-Identifier: AGPL-3.0-only
*/}}

{{- define "nucleus.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 45 | trimSuffix "-" -}}
{{- end -}}

{{/* Short enough for "-headless", a pod's ordinal and its revision label. */}}
{{- define "nucleus.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 45 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 45 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 45 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "nucleus.headless" -}}
{{- printf "%s-headless" (include "nucleus.fullname" .) -}}
{{- end -}}

{{/* The first pod's claim, by the name the StatefulSet gives it. */}}
{{- define "nucleus.firstClaim" -}}
{{- printf "data-%s-0" (include "nucleus.fullname" .) -}}
{{- end -}}

{{- define "nucleus.releaseLabels" -}}
app.kubernetes.io/name: {{ include "nucleus.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/* The server's pods, and nothing else of the release. */}}
{{- define "nucleus.selectorLabels" -}}
{{ include "nucleus.releaseLabels" . }}
app.kubernetes.io/component: server
{{- end -}}

{{- define "nucleus.labels" -}}
{{ include "nucleus.releaseLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{- end -}}

{{- define "nucleus.image" -}}
{{- if .Values.image.digest -}}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest -}}
{{- else -}}
{{- printf "%s:%s" .Values.image.repository (default .Chart.AppVersion .Values.image.tag) -}}
{{- end -}}
{{- end -}}

{{- define "nucleus.secretName" -}}
{{- default (include "nucleus.fullname" .) .Values.auth.existingSecret -}}
{{- end -}}

{{- define "nucleus.secretKey" -}}
{{- if .Values.auth.existingSecret -}}{{ .Values.auth.passwordKey }}{{- else -}}password{{- end -}}
{{- end -}}

{{- define "nucleus.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "nucleus.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{- define "nucleus.probe" -}}
httpGet:
  path: {{ .path }}
  port: metrics
  scheme: {{ if .root.Values.tls.enabled }}HTTPS{{ else }}HTTP{{ end }}
{{ toYaml .timings }}
{{- end -}}

{{/* A cluster's node <ordinal>, as the others reach it. */}}
{{- define "nucleus.nodeAddress" -}}
{{- printf "%s-%s.%s.%s.svc.%s:20035" (include "nucleus.fullname" .root) (toString .ordinal) (include "nucleus.headless" .root) .root.Release.Namespace .root.Values.cluster.clusterDomain -}}
{{- end -}}

{{/* What the schema cannot say. */}}
{{- define "nucleus.validate" -}}
{{- $v := .Values -}}
{{- if and $v.tls.enabled (not $v.tls.existingSecret) -}}
{{- fail "tls.enabled needs tls.existingSecret, a Secret with tls.crt and tls.key (and ca.crt for a cluster)" -}}
{{- end -}}
{{- if and $v.serviceMonitor.enabled $v.tls.enabled (not $v.serviceMonitor.tlsConfig) -}}
{{- fail "serviceMonitor.enabled with tls.enabled needs serviceMonitor.tlsConfig: how Prometheus checks the server's certificate" -}}
{{- end -}}
{{- if eq $v.auth.password "nucleus" -}}
{{- fail "auth.password: not nucleus, the default password everyone knows" -}}
{{- end -}}
{{- if $v.auth.existingSecret -}}
{{- $secret := lookup "v1" "Secret" .Release.Namespace $v.auth.existingSecret -}}
{{- if $secret -}}
{{- $password := get (default dict $secret.data) $v.auth.passwordKey | b64dec | trim -}}
{{- if or (eq $password "") (eq $password "nucleus") -}}
{{- fail (printf "Secret %s: its key %s is missing, empty or the default password" $v.auth.existingSecret $v.auth.passwordKey) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- if eq $v.mode "cluster" -}}
{{- if not (or $v.tls.enabled $v.cluster.unencrypted) -}}
{{- fail "mode cluster needs tls.enabled and tls.existingSecret: every row goes between the nodes over the network.  In the clear only by cluster.unencrypted: true" -}}
{{- end -}}
{{- if $v.pgCompat.enabled -}}
{{- fail "pgCompat.enabled is for mode single: on a cluster it would serve one node's own store, not the cluster's data" -}}
{{- end -}}
{{- if $v.server.history -}}
{{- fail "server.history is for mode single; a cluster's is cluster.nodeHistory" -}}
{{- end -}}
{{- if gt (int $v.cluster.votersPerRange) (int $v.cluster.replicas) -}}
{{- fail "cluster.votersPerRange is more than cluster.replicas" -}}
{{- end -}}
{{- if $v.cluster.initialize -}}
{{- $live := lookup "apps/v1" "StatefulSet" .Release.Namespace (include "nucleus.fullname" .) -}}
{{- if $live -}}
{{- if gt (int $live.spec.replicas) 0 -}}
{{- fail "cluster.initialize is for a new cluster's first step: this one runs, and would be stopped" -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- else if $v.cluster.initialize -}}
{{- fail "cluster.initialize goes with mode cluster" -}}
{{- end -}}
{{- end -}}

{{- define "nucleus.claimSpec" -}}
accessModes:
  {{- toYaml .Values.persistence.accessModes | nindent 2 }}
{{- with .Values.persistence.storageClassName }}
storageClassName: {{ . | quote }}
{{- end }}
resources:
  requests:
    storage: {{ .Values.persistence.size | quote }}
{{- end -}}
