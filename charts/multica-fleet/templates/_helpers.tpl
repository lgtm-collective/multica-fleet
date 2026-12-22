{{- define "fleet.labels" -}}
app.kubernetes.io/name: multica-fleet
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "fleet.join" -}}
{{- if . }}{{ join "," . }}{{ end }}
{{- end }}

{{- define "fleet.jsonMap" -}}
{{- if . }}{{ toJson . }}{{ end }}
{{- end }}
