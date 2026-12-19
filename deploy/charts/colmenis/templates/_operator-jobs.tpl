{{/* Closed rendering foundation for typed Colmenis operator jobs. */}}

{{- define "colmenis.operatorCronJob" -}}
{{- $root := .root -}}
{{- if eq .type "deletionDrain" -}}
{{- $job := $root.Values.operatorJobs.deletionDrain -}}
{{- range $label := list "app.kubernetes.io/name" "app.kubernetes.io/instance" "app.kubernetes.io/component" -}}
{{- if hasKey $job.podLabels $label -}}
{{- fail (printf "operatorJobs.deletionDrain.podLabels may not set chart-owned label %q" $label) -}}
{{- end -}}
{{- end -}}
apiVersion: batch/v1
kind: CronJob
metadata:
  name: {{ include "colmenis.cronJobName" (dict "root" $root "suffix" "deletion-drain") }}
  labels:
    {{- include "colmenis.labels" $root | nindent 4 }}
    app.kubernetes.io/component: deletion-drain
spec:
  schedule: {{ $job.schedule | quote }}
  concurrencyPolicy: Forbid
  successfulJobsHistoryLimit: {{ $job.successfulJobsHistoryLimit }}
  failedJobsHistoryLimit: {{ $job.failedJobsHistoryLimit }}
  jobTemplate:
    spec:
      activeDeadlineSeconds: {{ $job.activeDeadlineSeconds }}
      backoffLimit: 0
      template:
        metadata:
          labels:
            {{- include "colmenis.selectorLabels" $root | nindent 12 }}
            app.kubernetes.io/component: deletion-drain
            {{- include "colmenis.podLabelsWithVersion" (dict "root" $root "labels" $job.podLabels) | nindent 12 }}
          annotations:
            {{- toYaml $job.podAnnotations | nindent 12 }}
        spec:
          restartPolicy: Never
          terminationGracePeriodSeconds: {{ $job.terminationGracePeriodSeconds }}
          serviceAccountName: {{ default (include "colmenis.serviceAccountName" $root) $job.serviceAccountName }}
          automountServiceAccountToken: false
          enableServiceLinks: false
          securityContext:
            {{- toYaml $root.Values.relay.securityContext | nindent 12 }}
          {{- with $root.Values.image.pullSecrets }}
          imagePullSecrets:
            {{- toYaml . | nindent 12 }}
          {{- end }}
          containers:
            - name: deletion-drain
              image: {{ include "colmenis.image" $root }}
              imagePullPolicy: {{ $root.Values.image.pullPolicy }}
              securityContext:
                {{- omit $root.Values.relay.containerSecurityContext "readOnlyRootFilesystem" | toYaml | nindent 16 }}
                readOnlyRootFilesystem: true
              command: ["/usr/local/bin/colmenis-admin"]
              args: ["deletions", "drain"]
              env:
                - { name: COLMENIS_S3_ENDPOINT, value: {{ required "s3.endpoint is required when operatorJobs.deletionDrain.enabled=true" (include "colmenis.s3Endpoint" $root) | quote }} }
                - { name: COLMENIS_S3_BUCKET, value: {{ required "s3.bucket is required when operatorJobs.deletionDrain.enabled=true" $root.Values.s3.bucket | quote }} }
                - { name: COLMENIS_S3_REGION, value: {{ $root.Values.s3.region | quote }} }
                - { name: COLMENIS_S3_ADDRESSING_STYLE, value: {{ $root.Values.s3.addressingStyle | quote }} }
                - name: DATABASE_URL
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: DATABASE_URL
                - name: REDIS_URL
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: REDIS_URL
                - name: COLMENIS_S3_ACCESS_KEY
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: COLMENIS_S3_ACCESS_KEY
                      optional: true
                - name: COLMENIS_S3_SECRET_KEY
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: COLMENIS_S3_SECRET_KEY
                      optional: true
                - name: COLMENIS_OPENSEARCH_URL
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: COLMENIS_OPENSEARCH_URL
                      optional: true
                - name: COLMENIS_OPENSEARCH_USERNAME
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: COLMENIS_OPENSEARCH_USERNAME
                      optional: true
                - name: COLMENIS_OPENSEARCH_PASSWORD
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: COLMENIS_OPENSEARCH_PASSWORD
                      optional: true
                - name: COLMENIS_OPENSEARCH_AWS_SIGV4_SERVICE
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: COLMENIS_OPENSEARCH_AWS_SIGV4_SERVICE
                      optional: true
                - name: COLMENIS_OPENSEARCH_AWS_REGION
                  valueFrom:
                    secretKeyRef:
                      name: {{ include "colmenis.envSecretName" $root }}
                      key: COLMENIS_OPENSEARCH_AWS_REGION
                      optional: true
              resources:
                {{- toYaml $job.resources | nindent 16 }}
{{- else -}}
{{- fail (printf "unsupported typed operator job %q" .type) -}}
{{- end -}}
{{- end -}}
