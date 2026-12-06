# AI Tuner

AI Tuner is an open-source, LLM-guided tuner for CPU and GPU undervolting on Linux: a privileged hardware service applies small, bounded changes to tuning knobs (such as Ryzen Curve Optimizer offsets, boost overrides and GPU power limits), verifies each write by reading it back, keeps a last-known-good configuration that is restored at boot, and falls back to factory settings when stability is in doubt.
