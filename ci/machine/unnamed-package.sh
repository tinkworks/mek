#!/bin/sh
# What a job finds in place of a program of mek's list that its repository doesn't name (ci/machine/Dockerfile installs
# one copy for each package, with its name for PACKAGE).
echo "mek: this job ran \`${0##*/}\`, and its repository doesn't name the package \`PACKAGE\` in its \`packages\` setting." >&2
echo "mek: a maintainer adds it to the names already there: mek settings set packages NAME,NAME -R OWNER/REPOSITORY" >&2
exit 127
