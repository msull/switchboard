#!/bin/sh
cd "$(dirname "$0")" && swift --version 2>/dev/null | head -1 && swift decode.swift
