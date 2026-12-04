#!/bin/sh
# Test window: reads one line from its terminal and writes it to $SP/typed.txt.
IFS= read -r x
printf %s "$x" > "$SP/typed.txt"
sleep 120
