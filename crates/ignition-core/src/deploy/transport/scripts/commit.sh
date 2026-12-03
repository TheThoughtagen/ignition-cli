#!/bin/sh
# ign deploy: the on-box batch for a POSIX host (Phase 23, plan 23-06, D-01).
#
# Run by a fixed stub that has already compared the SHA-256 of this script and
# of work.tsv with the values the runner computed. Arguments:
#
#   commit.sh OP STAGING COLLECTION DEPLOY
#
# OP is one of commit, verify, unstage, restore, fingerprint, finalize,
# discard, probe and mirror. STAGING holds work.tsv and the files the work list
# names, COLLECTION is <data dir>/config/resources/<mode> and DEPLOY is
# <home>/ign-deploy/<gateway>/<mode>, all absolute.
#
# A path that starts with .core/ (quick 261102-cef, A2) names the core
# collection, <data dir>/config/resources/core, derived from COLLECTION and
# never taken from input. Only .core/ignition/tag-definition/... and
# .core/ignition/tag-type-definition/... are accepted. The core directory must
# already exist as a real directory and is never created; its snapshot and
# staging copies use the core/ slot beside files/, and an emptied directory in
# it is removed down to <module>/<type> only.
#
# The script reads work.tsv and the pre-rendered files beside it and nothing
# else. It never prints a path or a file's content: its one IGN-RESULT: line is
# ASCII JSON whose per-entry results are indices into the work list (a removed
# directory is [delete index, levels]). POSIX sh only.
#
# The gateway account (D-G1). The owner uid of config/resources, which this
# script never creates, is the account the gateway runs as; the mode
# collection is not asked, because a collection this script made belongs to
# this account. When that account is neither root nor the account this script
# runs as (`id -u`), it is given an explicit named ACL entry: each file put in
# a collection or in core gets u:<uid>:rw, set on the staged or restore copy
# after its mode and before the move, so it is never in place without it, and
# each directory made there gets u:<uid>:rwx and the default d:u:<uid>:rwx.
# A directory is made and given its entry from inside its parent, entered from
# the collection and proven by `pwd -P` to sit at the physical path
# config/resources had when the gateway account was read (made_dir), so a
# symlink swapped in on the path, the collection included, cannot carry the
# entry outside the collection; setfacl is physical (-P), so the new directory's own name, if
# swapped for a symlink, is skipped, never followed; and a directory that
# cannot take its entry is removed again. Before anything is written, probe, commit, mirror and a
# restore that puts a file back prove the step on a probe file and a probe
# directory in a private stage of their own directory, never in a collection:
# setfacl and getfacl exist, and getfacl reads the entry back with effective
# write access. A refusal is gateway_acl_tools, gateway_acl_write or
# gateway_acl_probe. When the gateway account is root or this account, none of
# this runs and nothing new is needed.
#
# Operation order and rules are the local host's (deploy/apply/host.rs).
# Residual, recorded in the plan as FA-23-05: a shell cannot open a path
# relative to a descriptor, so each check below walks the path with `[ -L ]`
# and acts on it a moment later; a writer with access to the collection can
# race that gap (the ACL entry on a new directory is the exception: it is set
# from inside a parent proven to be in place, see made_dir). File modes (0644, directories 0755) and
# `mv` across file systems are proven only against a local Linux-style shell;
# across file systems `mv` copies the file, and the entry with it only as far
# as `mv` copies ACLs.

# shellcheck disable=SC2015
set -eu
umask 022
LC_ALL=C
export LC_ALL

OP=${1:-}
ST=${2:-}
CO=${3:-}
DE=${4:-}
TAB=$(printf '\t')
NL='
'
WORK=$ST/work.tsv
CR=${CO%/*}/core

# The commit's time budget (the B record) counts from here. T0 is empty when
# the clock cannot be read, which means no deadline can be enforced.
T0=$(date +%s 2>/dev/null) || T0=''
case $T0 in
  '' | *[!0-9]*) T0='' ;;
esac
BUDGET=''
DEADLINE=0

# A control directory (.ign-ctl-*, made by the runner for an operation that has
# no staging directory of its own) holds this script and its work list; it is
# removed when the script exits, whatever the outcome, so a staged copy the
# script moved away never leaves the runner a file it cannot delete one by one.
cleanup_ctl() {
  case ${ST##*/} in
    .ign-ctl-*)
      if [ -d "$ST" ] && [ ! -L "$ST" ]; then
        rm -rf -- "$ST"
      fi
      ;;
  esac
}
trap cleanup_ctl EXIT

# ---- output ------------------------------------------------------------------

emit() {
  printf 'IGN-RESULT:%s\n' "$1"
}

# refuse CODE TEXT [EXTRA]: nothing was written; one result line, exit 0.
refuse() {
  emit "{\"ok\":0,\"err\":\"$1\",\"detail\":\"$2\"${3:+,$3}}"
  exit 0
}

# ---- primitives --------------------------------------------------------------

is_hex64() {
  case $1 in
    *[!0-9a-f]*) return 1 ;;
  esac
  [ "${#1}" -eq 64 ]
}

# A hash or "-".
is_hex_or_dash() {
  [ "$1" = "-" ] || is_hex64 "$1"
}

if command -v sha256sum >/dev/null 2>&1; then
  SHA=sha256sum
elif command -v shasum >/dev/null 2>&1; then
  SHA='shasum -a 256'
else
  refuse no_sha256 "the host has neither sha256sum nor shasum"
fi

# hash_file PATH: H becomes the file's SHA-256; fails when it cannot be read.
hash_file() {
  H=$($SHA 2>/dev/null <"$1") || return 1
  H=${H%% *}
  is_hex64 "$H"
}

real_dir() {
  [ -d "$1" ] && [ ! -L "$1" ]
}

# classify BASE REL: what BASE/REL is, without following a symlink. KIND
# becomes absent, file, dir, symlink or unsafe. A symlink on the way is
# symlink; a special file, a file where a directory is needed and a directory
# that cannot be searched are unsafe.
classify() {
  KIND=dir
  if [ ! -e "$1" ] && [ ! -L "$1" ]; then
    KIND=absent
    return 0
  fi
  _cur=$1
  _oldifs=$IFS
  IFS=/
  set -f
  # shellcheck disable=SC2086
  set -- $2
  set +f
  IFS=$_oldifs
  while [ $# -gt 0 ]; do
    _parent=$_cur
    _cur=$_cur/$1
    shift
    if [ -L "$_cur" ]; then
      KIND=symlink
      return 0
    fi
    if [ -d "$_cur" ]; then
      KIND=dir
    elif [ -f "$_cur" ]; then
      KIND='file'
      if [ $# -gt 0 ]; then
        KIND=unsafe
        return 0
      fi
    elif [ -e "$_cur" ]; then
      KIND=unsafe
      return 0
    else
      if [ -x "$_parent" ]; then
        KIND=absent
      else
        KIND=unsafe
      fi
      return 0
    fi
  done
  return 0
}

# live BASE REL: LIVE becomes the SHA-256 of BASE/REL, "-" when absent and
# "!" when it is not a plain regular file reached without a symlink.
live() {
  classify "$1" "$2"
  case $KIND in
    absent) LIVE=- ;;
    file)
      if hash_file "$1/$2"; then
        LIVE=$H
      else
        LIVE='!'
      fi
      ;;
    *) LIVE='!' ;;
  esac
}

# plain_abs PATH: absolute, no empty, . or .. component, no control character.
plain_abs() {
  case $1 in
    /*) ;;
    *) return 1 ;;
  esac
  case $1 in
    *[[:cntrl:]]*) return 1 ;;
  esac
  case "$1/" in
    */./* | */../* | *//*) return 1 ;;
  esac
  return 0
}

# plain_name NAME: one path component that may name a gateway, a mode or a run.
plain_name() {
  case $1 in
    '' | . | .. | .* | */* | *\\* | *[[:cntrl:]]*) return 1 ;;
  esac
  return 0
}

# collection_path REL: <module>/<type>/<name>..., no dot-named or gateway-owned
# component, no control character.
collection_path() {
  case $1 in
    '' | /* | */ | *//* | *[[:cntrl:]]*) return 1 ;;
  esac
  _oldifs=$IFS
  IFS=/
  set -f
  # shellcheck disable=SC2086
  set -- $1
  set +f
  IFS=$_oldifs
  [ $# -ge 3 ] || return 1
  for _c in "$@"; do
    case $_c in
      .* | config-mode.json) return 1 ;;
    esac
  done
  return 0
}

# apply_key KEY: a collection path, or a .core/ key of one of the two tag types
# a redundant pair writes into core whose rest is a collection path.
apply_key() {
  case $1 in
    .core/ignition/tag-definition/* | .core/ignition/tag-type-definition/*)
      collection_path "${1#.core/}"
      ;;
    .core/*) return 1 ;;
    *) collection_path "$1" ;;
  esac
}

# key_path KEY: BASE becomes the collection KEY names, REL its collection path
# and SLOT its snapshot and staging slot (files or core).
key_path() {
  case $1 in
    .core/*)
      BASE=$CR
      REL=${1#.core/}
      SLOT=core
      ;;
    *)
      BASE=$CO
      REL=$1
      SLOT=files
      ;;
  esac
}

# depth_of REL: DEPTH becomes the number of components of REL.
depth_of() {
  DEPTH=1
  _t=$1
  while :; do
    case $_t in
      */*)
        _t=${_t#*/}
        DEPTH=$((DEPTH + 1))
        ;;
      *) break ;;
    esac
  done
}

# has_entries DIR: success when DIR holds anything.
has_entries() {
  for _e in "$1"/* "$1"/.[!.]* "$1"/..?*; do
    if [ -e "$_e" ] || [ -L "$_e" ]; then
      return 0
    fi
  done
  return 1
}

# ---- the gateway account (D-G1) -----------------------------------------------

# gateway_account: GU becomes the owner uid of config/resources, which this
# script never creates (a collection it made is its own, so the collection
# cannot say who the gateway is), and ACL becomes 1 when that account is
# neither root nor this one. RESP becomes the physical path of config/resources
# at that moment, the anchor every made_dir is held to (empty when it cannot
# be read, and then no directory is made). An owner that cannot be read leaves
# ACL 0, as the .git restore does.
gateway_account() {
  GU='' ACL=0
  if real_dir "${CO%/*}"; then
    _ls=$(ls -ldn -- "${CO%/*}" 2>/dev/null) || _ls=''
    set -f
    # shellcheck disable=SC2086
    set -- $_ls
    set +f
    GU=${3:-}
  fi
  case $GU in
    '' | *[!0-9]*)
      GU=''
      return 0
      ;;
  esac
  _me=$(id -u 2>/dev/null) || _me=''
  if [ "$GU" != 0 ] && [ "$GU" != "$_me" ]; then
    ACL=1
    RESP=$(cd -P -- "${CO%/*}" 2>/dev/null && pwd -P) || RESP=''
  fi
  return 0
}

# acl_entry PATH: AENTRY becomes the line of getfacl's numeric listing of PATH
# that names the gateway account, empty when there is none.
acl_entry() {
  AENTRY=''
  _out=$(getfacl -n -p "$1" 2>/dev/null) || _out=''
  _oldifs=$IFS
  IFS=$NL
  set -f
  for _l in $_out; do
    case $_l in
      "user:$GU:"*)
        AENTRY=$_l
        break
        ;;
    esac
  done
  set +f
  IFS=$_oldifs
}

# acl_writes LINE: LINE is the entry user:GU:rw.. and its effective rights,
# when getfacl shows them after a space or a tab, keep w (WR-B4).
acl_writes() {
  case $1 in
    "user:$GU:rw"*) ;;
    *) return 1 ;;
  esac
  case $1 in
    *'#effective:'?w*) return 0 ;;
    *'#effective:'*) return 1 ;;
  esac
  return 0
}

# acl_ready: the step can work, proven as the .git probe's ag() proves it:
# setfacl and getfacl exist, and in a stage made in this script's own
# directory with `mkdir -m 700` (atomic, refused when anything is at its name,
# so a planted link is never followed) an empty probe file takes u:GU:rw and
# the stage u:GU:rwx with its default, and getfacl reads both back with
# effective write access. Otherwise ACLERR becomes gateway_acl_tools,
# gateway_acl_write or gateway_acl_probe and the status is 1. The stage is
# removed either way.
acl_ready() {
  ACLERR=''
  if ! command -v setfacl >/dev/null 2>&1 || ! command -v getfacl >/dev/null 2>&1; then
    ACLERR=gateway_acl_tools
    return 1
  fi
  _as=$ST/.ign-acl-$$
  _af=$_as/p
  if ! mkdir -m 700 -- "$_as" 2>/dev/null; then
    ACLERR=gateway_acl_probe
    return 1
  fi
  if ! (
    set -C
    : >"$_af"
  ) 2>/dev/null; then
    ACLERR=gateway_acl_probe
  elif ! setfacl -P -m "u:$GU:rw" "$_af" 2>/dev/null ||
    ! setfacl -P -m "u:$GU:rwx,d:u:$GU:rwx" "$_as" 2>/dev/null; then
    ACLERR=gateway_acl_write
  else
    acl_entry "$_af"
    acl_writes "$AENTRY" || ACLERR=gateway_acl_write
    acl_entry "$_as"
    acl_writes "$AENTRY" || ACLERR=gateway_acl_write
  fi
  rm -f -- "$_af"
  rmdir -- "$_as" 2>/dev/null || :
  [ -z "$ACLERR" ]
}

# acl_gate: before the first write of an operation, find the gateway account
# and, when it needs its entry, refuse unless acl_ready proves the step.
# Nothing has been written when it refuses.
acl_gate() {
  gateway_account
  [ "$ACL" -eq 1 ] || return 0
  acl_ready && return 0
  case $ACLERR in
    gateway_acl_tools)
      refuse gateway_acl_tools "the gateway account needs a named ACL entry and the host has no setfacl or getfacl"
      ;;
    gateway_acl_write)
      refuse gateway_acl_write "a named ACL entry would not give the gateway account effective write access"
      ;;
    *)
      refuse gateway_acl_probe "the ACL probe could not be made in the deploy account's directory"
      ;;
  esac
}

# acl_file FILE: the gateway account's entry on a copy about to be moved into
# place. Nothing when ACL is 0.
acl_file() {
  [ "$ACL" -eq 1 ] || return 0
  setfacl -P -m "u:$GU:rw" "$1" 2>/dev/null
}

# anchored_cd DIR: enter DIR, which is config/resources, a collection (CO or
# CR) or a directory below one, proving it is in place: the anchor
# (config/resources or the collection) is entered physically and `pwd -P`
# must be RESP, or RESP/<mode> or RESP/core, then DIR is entered from it and
# `pwd -P` must be that path followed by the rest of DIR. That holds only when
# the directory entered sits at that path, whatever was followed on the way,
# so a collection or a folder swapped for a symlink since the gateway account
# was read is refused. Run in a subshell; 1 when DIR is not in place.
anchored_cd() {
  [ -n "$RESP" ] || return 1
  case $1 in
    "${CO%/*}") _ab=$1 _want=$RESP ;;
    "$CO" | "$CO"/*) _ab=$CO _want=$RESP/${CO##*/} ;;
    "$CR" | "$CR"/*) _ab=$CR _want=$RESP/core ;;
    *) return 1 ;;
  esac
  cd -P -- "$_ab" 2>/dev/null || return 1
  [ "$(pwd -P)" = "$_want" ] || return 1
  _rest=${1#"$_ab"}
  if [ -n "$_rest" ]; then
    cd -P -- ".$_rest" 2>/dev/null || return 1
    [ "$(pwd -P)" = "$_want$_rest" ] || return 1
  fi
  return 0
}

# made_dir DIR: make DIR (its parent exists) and give the gateway account its
# entry, access and default (D-G1). Both are done from inside the parent,
# entered by anchored_cd, on ./<name>, so a path swapped after the parent is
# proven reaches neither; a directory that cannot take the entry is removed
# again, so no later run finds it in place without it. 1 when it cannot be
# made, 2 when it cannot take the entry. Only for ACL 1.
made_dir() {
  (
    anchored_cd "${1%/*}" || exit 1
    mkdir -- "./${1##*/}" || exit 1
    if ! setfacl -P -m "u:$GU:rwx,d:u:$GU:rwx" "./${1##*/}" 2>/dev/null; then
      rmdir -- "./${1##*/}" 2>/dev/null || :
      exit 2
    fi
  )
}

# ---- the work list --------------------------------------------------------------

# check_work: read work.tsv once, refuse anything that is not exactly what the
# runner writes, and set RUN GW MD WOP RETRIES BUDGET SRC JSEEN LNEW HAVE_L and
# the counts NW ND NX NP NF, HAVE_J and RECDOC (the staged record's name).
check_work() {
  if [ ! -f "$WORK" ] || [ -L "$WORK" ]; then
    refuse bad_work "there is no work list"
  fi
  RUN='' GW='' MD='' WOP='' RETRIES=3 SRC='' JSEEN='-' LNEW='' BUDGET=''
  _have_b=0
  HAVE_L=0 NW=0 ND=0 NX=0 NP=0 NF=0 HAVE_CORE=0
  _have_t=0 _have_s=0 HAVE_J=0 RECDOC=''
  _first=1
  while IFS=$TAB read -r k a b c d; do
    if [ "$_first" -eq 1 ]; then
      _first=0
      [ "$k" = 'ign-work 1' ] || refuse bad_work "the work list header is wrong"
      continue
    fi
    case $k in
      R)
        [ -z "$RUN" ] && [ -n "$a" ] || refuse bad_work "a run record is repeated"
        RUN=$a
        ;;
      G)
        [ -z "$GW" ] && [ -n "$a" ] || refuse bad_work "a gateway record is repeated"
        GW=$a
        ;;
      M)
        [ -z "$MD" ] && [ -n "$a" ] || refuse bad_work "a mode record is repeated"
        MD=$a
        ;;
      O)
        [ -z "$WOP" ] && [ -n "$a" ] || refuse bad_work "an operation record is repeated"
        WOP=$a
        ;;
      T)
        [ "$_have_t" -eq 0 ] || refuse bad_work "a retry record is repeated"
        _have_t=1
        case $a in
          '' | *[!0-9]*) refuse bad_work "the retry count is not a number" ;;
        esac
        [ "${#a}" -le 2 ] && [ "$a" -le 10 ] || refuse bad_work "the retry count is over the limit"
        RETRIES=$a
        ;;
      B)
        [ "$_have_b" -eq 0 ] || refuse bad_work "a time budget record is repeated"
        _have_b=1
        case $a in
          '' | *[!0-9]*) refuse bad_work "the time budget is not a number" ;;
        esac
        [ "${#a}" -le 4 ] && [ "$a" -ge 1 ] && [ "$a" -le 7200 ] ||
          refuse bad_work "the time budget is out of range"
        BUDGET=$a
        ;;
      J)
        [ "$HAVE_J" -eq 0 ] || refuse bad_work "a journal record is repeated"
        HAVE_J=1
        is_hex_or_dash "$a" || refuse bad_work "the journal hash is wrong"
        JSEEN=$a
        ;;
      S)
        [ "$_have_s" -eq 0 ] || refuse bad_work "a source record is repeated"
        _have_s=1
        plain_abs "$a" || refuse bad_work "the staged files directory is wrong"
        SRC=$a
        ;;
      F)
        case $a in
          journal.snapshotting.json | journal.ready.json | journal.writing.json | journal.written.json | journal.restoring.json | record.applying.json | record.applied.json | record.rolled_back.json) ;;
          *) refuse bad_work "a staged file name is wrong" ;;
        esac
        is_hex64 "$b" || refuse bad_work "a staged file hash is wrong"
        case $a in
          record.*) RECDOC=$a ;;
        esac
        NF=$((NF + 1))
        ;;
      W)
        [ "$a" = "$NW" ] || refuse bad_work "a write index is wrong"
        is_hex64 "$b" || refuse bad_work "a write hash is wrong"
        is_hex_or_dash "$c" || refuse bad_work "a write pre-image hash is wrong"
        if [ "$OP" = mirror ]; then
          collection_path "$d" || refuse bad_work "a write path is wrong"
        else
          apply_key "$d" || refuse bad_work "a write path is wrong"
        fi
        case $d in
          .core/*) HAVE_CORE=1 ;;
        esac
        NW=$((NW + 1))
        ;;
      D)
        [ "$a" = "$ND" ] || refuse bad_work "a delete index is wrong"
        is_hex64 "$b" || refuse bad_work "a delete pre-image hash is wrong"
        apply_key "$c" || refuse bad_work "a delete path is wrong"
        case $c in
          .core/*) HAVE_CORE=1 ;;
        esac
        ND=$((ND + 1))
        ;;
      X)
        [ "$a" = "$NX" ] || refuse bad_work "a mirror delete index is wrong"
        collection_path "$b" || refuse bad_work "a mirror delete path is wrong"
        NX=$((NX + 1))
        ;;
      L)
        [ "$HAVE_L" -eq 0 ] || refuse bad_work "a ledger record is repeated"
        is_hex64 "$a" || refuse bad_work "the ledger hash is wrong"
        is_hex_or_dash "$b" || refuse bad_work "the prior ledger hash is wrong"
        HAVE_L=1
        LNEW=$a
        ;;
      P)
        [ "$a" = "$NP" ] || refuse bad_work "a restore index is wrong"
        is_hex_or_dash "$b" || refuse bad_work "a restore hash is wrong"
        if [ "$c" != 'ledger.json' ]; then
          apply_key "$c" || refuse bad_work "a restore path is wrong"
        fi
        case $c in
          .core/*) HAVE_CORE=1 ;;
        esac
        NP=$((NP + 1))
        ;;
      *) refuse bad_work "the work list holds a record this script does not know" ;;
    esac
  done <"$WORK"
  [ -n "$WOP" ] && [ -n "$MD" ] && [ -n "$RUN" ] && [ -n "$GW" ] ||
    refuse bad_work "the work list is missing a record"
  # verify reads the commit list a commit is about to run
  case $OP:$WOP in
    verify:commit) ;;
    *) [ "$WOP" = "$OP" ] || refuse bad_work "the work list is for another operation" ;;
  esac
  plain_name "$MD" || refuse bad_work "the mode is wrong"
  case $OP in
    probe | fingerprint)
      [ "$RUN" = '-' ] || refuse bad_work "this operation belongs to no run"
      plain_name "$GW" || refuse bad_work "the gateway is wrong"
      ;;
    mirror)
      [ "$RUN" = '-' ] && [ "$GW" = '-' ] || refuse bad_work "this operation belongs to no run"
      ;;
    *)
      plain_name "$RUN" && plain_name "$GW" || refuse bad_work "the run or gateway is wrong"
      case $RUN in
        *[!A-Za-z0-9._-]*) refuse bad_work "the run id is wrong" ;;
      esac
      [ "${#RUN}" -le 128 ] || refuse bad_work "the run id is too long"
      ;;
  esac
  case $OP in
    restore | finalize | discard)
      [ "$HAVE_J" -eq 1 ] || refuse bad_work "the work list does not say which journal was seen"
      ;;
  esac
}

# check_roots: the three roots are plain absolute paths of the shape the
# runner builds for this work list, and none of the directories this script
# creates inside is a symlink.
check_roots() {
  plain_abs "$ST" && plain_abs "$CO" && plain_abs "$DE" || refuse bad_roots "a root is not a plain absolute path"
  case $CO in
    */config/resources/"$MD") ;;
    *) refuse bad_roots "the collection is not the mode collection" ;;
  esac
  if [ -L "$CO" ]; then
    refuse unsafe "the mode collection is a symlink"
  fi
  # The core collection is checked only for a list that names it, and never
  # created; the probe reports its problems instead of refusing.
  if [ "$HAVE_CORE" -eq 1 ] && [ "$OP" != probe ]; then
    if [ -L "$CR" ]; then
      refuse core_symlink "config/resources/core is a symlink"
    fi
    case $OP in
      commit | verify)
        if [ -d "$CR" ]; then
          :
        elif [ -e "$CR" ]; then
          refuse core_not_dir "config/resources/core is not a directory"
        else
          refuse core_missing "config/resources/core does not exist and is never created"
        fi
        ;;
    esac
  fi
  case $OP in
    commit | verify | restore | finalize | discard | unstage | probe | fingerprint)
      case $DE in
        */ign-deploy/"$GW"/"$MD") ;;
        *) refuse bad_roots "the deploy directory is not this gateway and mode" ;;
      esac
      _d=$DE
      for _n in 1 2 3; do
        if [ -L "$_d" ]; then
          refuse unsafe "the deploy directory is or is below a symlink"
        fi
        _d=${_d%/*}
      done
      ;;
  esac
  case $OP in
    commit | verify)
      [ "$ST" = "$DE/staging/$RUN" ] || refuse bad_roots "the staging directory is not this run's"
      ;;
  esac
}

# srcdir: where the staged files are.
srcdir() {
  SRCDIR=${SRC:-$ST/files}
}

# staged_of KEY: STAGED_DIR and STAGED_REL become where the staged copy of the
# write KEY is: SRCDIR for a mode path, the core/ slot for a .core/ key.
staged_of() {
  case $1 in
    .core/*)
      STAGED_DIR=$ST/core
      STAGED_REL=${1#.core/}
      ;;
    *)
      STAGED_DIR=$SRCDIR
      STAGED_REL=$1
      ;;
  esac
}

# ---- staged files ------------------------------------------------------------------

# verify_staged: every pre-rendered file, staged copy and the staged ledger is
# a regular file with the hash the work list gives. On a mismatch the indices
# are in BAD and the status is 1.
verify_staged() {
  BAD=''
  srcdir
  while IFS=$TAB read -r k a b c d; do
    case $k in
      F)
        if [ -L "$ST/$a" ] || ! hash_file "$ST/$a" || [ "$H" != "$b" ]; then
          BAD=${BAD:+$BAD,}\"F$a\"
        fi
        ;;
      W)
        staged_of "$d"
        classify "$STAGED_DIR" "$STAGED_REL"
        if [ "$KIND" != file ] || ! hash_file "$STAGED_DIR/$STAGED_REL" || [ "$H" != "$b" ]; then
          BAD=${BAD:+$BAD,}\"W$a\"
        fi
        ;;
      L)
        if [ -L "$ST/ledger.json" ] || ! hash_file "$ST/ledger.json" || [ "$H" != "$a" ]; then
          BAD=${BAD:+$BAD,}\"L\"
        fi
        ;;
    esac
  done <"$WORK"
  [ -z "$BAD" ]
}

# ---- journal and record installs ----------------------------------------------------------

# replace_with SRC DEST: copy SRC beside DEST and rename it over DEST.
replace_with() {
  _tmp=$2.ign-tmp
  rm -f -- "$_tmp"
  cp -- "$1" "$_tmp" || return 1
  chmod 600 "$_tmp" || {
    rm -f -- "$_tmp"
    return 1
  }
  mv -f -- "$_tmp" "$2" || {
    rm -f -- "$_tmp"
    return 1
  }
}

# create_journal SRC: put SRC at DEPLOY/journal.json, whole or not at all.
# 0 created, 1 one is already there, 2 it could not be created.
create_journal() {
  _j=$DE/journal.json
  if [ -e "$_j" ] || [ -L "$_j" ]; then
    return 1
  fi
  _tmp=$DE/journal.json.ign-new
  rm -f -- "$_tmp"
  cp -- "$1" "$_tmp" || return 2
  chmod 600 "$_tmp" || {
    rm -f -- "$_tmp"
    return 2
  }
  if ln -- "$_tmp" "$_j" 2>/dev/null; then
    rm -f -- "$_tmp"
    return 0
  fi
  rm -f -- "$_tmp"
  if [ -e "$_j" ] || [ -L "$_j" ]; then
    return 1
  fi
  # No hard links on this file system: fall back to an exclusive create.
  if (
    set -C
    cat -- "$1" >"$_j"
  ) 2>/dev/null; then
    chmod 600 "$_j" || return 2
    return 0
  fi
  if [ -e "$_j" ] || [ -L "$_j" ]; then
    return 1
  fi
  return 2
}

# abort_before_move: undo a commit that has not moved a file.
abort_before_move() {
  if real_dir "$DE/snapshots"; then
    rm -rf -- "$DE/snapshots/$RUN"
  fi
  rm -f -- "$DE/journal.json"
}

# ---- commit ------------------------------------------------------------------------------

MOVED='' DELETED='' DIRS='' STALE='' FAIL='' REMOVED=$NL RMWHAT='' CREATED='' RESTORED=''
BASE='' REL='' SLOT='' STAGED_DIR='' STAGED_REL=''
SNAPBAD=''
BAD=''
H=''
KIND=''
LIVE=''
DEPTH=1
SRCDIR=''
GU='' ACL=0 ACLERR='' AENTRY='' RESP=''


fail_json() {
  if [ -n "$FAIL" ]; then
    printf '"%s"' "$FAIL"
  else
    printf 'null'
  fi
}

report() {
  emit "{\"ok\":1,\"phase\":\"$1\",\"stale\":[$STALE],\"moved\":[$MOVED],\"deleted\":[$DELETED],\"dirs\":[$DIRS],\"fail\":$(fail_json),\"deadline\":$DEADLINE}"
}

# stale_check: set STALE to the entries whose live state is not the pre-image.
stale_check() {
  STALE=''
  while IFS=$TAB read -r k a b c d; do
    case $k in
      W)
        key_path "$d"
        live "$BASE" "$REL"
        _pre=$c
        if [ "$LIVE" != "$_pre" ]; then
          STALE=${STALE:+$STALE,}\"W$a\"
        fi
        ;;
      D)
        key_path "$c"
        live "$BASE" "$REL"
        if [ "$LIVE" != "$b" ]; then
          STALE=${STALE:+$STALE,}\"D$a\"
        fi
        ;;
      L)
        live "$DE" ledger.json
        if [ "$LIVE" != "$b" ]; then
          STALE=${STALE:+$STALE,}\"L\"
        fi
        ;;
    esac
  done <"$WORK"
  [ -z "$STALE" ]
}

# snapshot_one BASE REL PRE DEST: copy BASE/REL to DEST (private) and verify
# it. 1 when the live file is not the pre-image, 2 on an error. SNAPBAD names
# the entry for a stale report.
snapshot_one() {
  classify "$1" "$2"
  [ "$KIND" = file ] || return 1
  if [ -e "$4" ] || [ -L "$4" ]; then
    return 2
  fi
  mkdir -p -- "${4%/*}" || return 2
  cp -- "$1/$2" "$4" || return 1
  chmod 600 "$4" || return 2
  hash_file "$4" || return 2
  [ "$H" = "$3" ] || return 1
  return 0
}

# snapshot_all: copy each existing pre-image and the prior ledger. 0 done, 1
# stale, 2 error.
snapshot_all() {
  SNAPBAD=''
  if [ -e "$DE/snapshots" ] || [ -L "$DE/snapshots" ]; then
    real_dir "$DE/snapshots" || return 2
  fi
  mkdir -p -- "$DE/snapshots/$RUN" || return 2
  while IFS=$TAB read -r k a b c d; do
    case $k in
      W)
        if [ "$c" != '-' ]; then
          SNAPBAD=\"W$a\"
          key_path "$d"
          snapshot_one "$BASE" "$REL" "$c" "$DE/snapshots/$RUN/$SLOT/$REL" || return $?
        fi
        ;;
      D)
        SNAPBAD=\"D$a\"
        key_path "$c"
        snapshot_one "$BASE" "$REL" "$b" "$DE/snapshots/$RUN/$SLOT/$REL" || return $?
        ;;
      L)
        if [ "$b" != '-' ]; then
          SNAPBAD=\"L\"
          snapshot_one "$DE" ledger.json "$b" "$DE/snapshots/$RUN/ledger.json" || return $?
        fi
        ;;
    esac
  done <"$WORK"
  return 0
}

# make_parents REL [BASE]: create the directories above BASE/REL (BASE is CO
# when not given) that are missing, each with the gateway account's entry
# (D-G1). BASE itself is never created here. 1 when a directory cannot be
# made, 2 when it cannot take the entry.
make_parents() {
  _dir=${1%/*}
  _cur=${2:-$CO}
  _oldifs=$IFS
  IFS=/
  set -f
  # shellcheck disable=SC2086
  set -- $_dir
  set +f
  IFS=$_oldifs
  for _c in "$@"; do
    _cur=$_cur/$_c
    if [ -L "$_cur" ]; then
      return 1
    fi
    if [ -d "$_cur" ]; then
      continue
    fi
    if [ -e "$_cur" ]; then
      return 1
    fi
    if [ "$ACL" -eq 1 ]; then
      made_dir "$_cur" || return $?
    else
      mkdir -- "$_cur" || return 1
    fi
  done
  return 0
}

# ensure_collection: the mode collection exists (created when missing, with
# the gateway account's entry, D-G1).
ensure_collection() {
  if [ -L "$CO" ]; then
    return 1
  fi
  if [ -d "$CO" ]; then
    return 0
  fi
  _res=${CO%/*}
  if [ ! -d "$_res" ] || [ -L "$_res" ]; then
    return 1
  fi
  if [ "$ACL" -eq 1 ]; then
    made_dir "$CO" || return 1
    return 0
  fi
  mkdir -- "$CO"
}

# over_budget WHAT: the commit's time budget is spent. Sets FAIL (naming WHAT,
# an entry by index) and DEADLINE=1 and succeeds when it is; fails when there is
# no budget, no readable clock, or time is left. No move, delete or retry
# starts after the budget (review WR-04).
over_budget() {
  [ -n "$BUDGET" ] && [ -n "$T0" ] || return 1
  _now=$(date +%s 2>/dev/null) || return 1
  case $_now in
    '' | *[!0-9]*) return 1 ;;
  esac
  [ $((_now - T0)) -ge "$BUDGET" ] || return 1
  FAIL="$1: the commit's time budget ran out"
  DEADLINE=1
  return 0
}

# move_one INDEX KEY SHA: move the staged copy over the target. Sets FAIL and
# fails when it cannot.
move_one() {
  _i=$1
  _sha=$3
  key_path "$2"
  _base=$BASE
  _rel=$REL
  staged_of "$2"
  _src=$STAGED_DIR/$STAGED_REL
  classify "$_base" "$_rel"
  case $KIND in
    absent | file) ;;
    *)
      FAIL="write $_i: the target is no longer a regular file"
      return 1
      ;;
  esac
  classify "$STAGED_DIR" "$STAGED_REL"
  if [ "$KIND" != file ] || ! hash_file "$_src" || [ "$H" != "$_sha" ]; then
    FAIL="write $_i: the staged copy changed"
    return 1
  fi
  # Never move a file onto itself (C7a-4: that deletes it).
  if [ -e "$_base/$_rel" ] && [ "$_src" -ef "$_base/$_rel" ]; then
    FAIL="write $_i: the staged copy is the target itself"
    return 1
  fi
  make_parents "$_rel" "$_base" && _mp=0 || _mp=$?
  case $_mp in
    0) ;;
    2)
      FAIL="write $_i: cannot give the gateway account access to a new directory"
      return 1
      ;;
    *)
      FAIL="write $_i: cannot create the directories"
      return 1
      ;;
  esac
  if ! chmod 644 "$_src"; then
    FAIL="write $_i: cannot set the file mode"
    return 1
  fi
  # after the mode (chmod rewrites the mask an entry is limited by), before
  # the move, so the file is never in place without it (D-G1)
  if ! acl_file "$_src"; then
    FAIL="write $_i: cannot give the gateway account access to the file"
    return 1
  fi
  _attempt=0
  while :; do
    if mv -f -- "$_src" "$_base/$_rel" 2>/dev/null; then
      break
    fi
    _attempt=$((_attempt + 1))
    if [ "$_attempt" -gt "$RETRIES" ]; then
      FAIL="write $_i: cannot move the file into place"
      return 1
    fi
    if over_budget "write $_i"; then
      return 1
    fi
    sleep 1
  done
  if ! hash_file "$_base/$_rel" || [ "$H" != "$_sha" ]; then
    FAIL="write $_i: the file in place does not match its hash"
    return 1
  fi
  return 0
}

# moves: step 6. Stops at the first failure.
moves() {
  while IFS=$TAB read -r k a b c d; do
    if [ "$k" = W ]; then
      if over_budget "write $a"; then
        return 1
      fi
      move_one "$a" "$d" "$b" || return 1
      MOVED=${MOVED:+$MOVED,}$a
    fi
  done <"$WORK"
  return 0
}

# rmdir_up INDEX KEY: remove the directories the removal of KEY emptied,
# deepest first, never <module>/<type> or above, except the emptied type
# folder of the two tag types a redundant pair cannot sync from a mode
# collection (ignition/tag-definition, ignition/tag-type-definition): an empty
# one alone stops the backup from syncing. In core (a .core/ key) the floor is
# <module>/<type> on the collection path, so core/ignition/<type> stays. The
# module directory always stays. Levels are counted on the collection path. A
# collection that is not a real directory is left alone.
rmdir_up() {
  _i=$1
  key_path "$2"
  _rb=$BASE
  _dir=${REL%/*}
  case $2 in
    ignition/tag-definition/* | ignition/tag-type-definition/*) _floor=2 ;;
    *) _floor=3 ;;
  esac
  real_dir "$_rb" || return 0
  depth_of "$_dir"
  while [ "$DEPTH" -ge "$_floor" ]; do
    case $REMOVED in
      *"$NL$SLOT/$_dir$NL"*) ;;
      *)
        classify "$_rb" "$_dir"
        case $KIND in
          dir)
            if rmdir -- "$_rb/$_dir" 2>/dev/null; then
              REMOVED=$REMOVED$SLOT/$_dir$NL
              DIRS=${DIRS:+$DIRS,}[$_i,$DEPTH]
            elif has_entries "$_rb/$_dir"; then
              return 0
            else
              FAIL="$RMWHAT: cannot remove an emptied directory"
              return 1
            fi
            ;;
          absent) ;;
          *)
            FAIL="$RMWHAT: an emptied directory is not a real directory"
            return 1
            ;;
        esac
        ;;
    esac
    _dir=${_dir%/*}
    DEPTH=$((DEPTH - 1))
  done
  return 0
}

# deletes: step 7. The delete set, then the directories it emptied.
deletes() {
  while IFS=$TAB read -r k a b c d; do
    if [ "$k" = D ]; then
      if over_budget "delete $a"; then
        return 1
      fi
      key_path "$c"
      classify "$BASE" "$REL"
      if [ "$KIND" != file ]; then
        FAIL="delete $a: the target is no longer a regular file"
        return 1
      fi
      if ! rm -- "$BASE/$REL"; then
        FAIL="delete $a: cannot delete the file"
        return 1
      fi
      DELETED=${DELETED:+$DELETED,}$a
    fi
  done <"$WORK"
  while IFS=$TAB read -r k a b c d; do
    if [ "$k" = D ]; then
      RMWHAT="delete $a"
      rmdir_up "$a" "$c" || return 1
    fi
  done <"$WORK"
  return 0
}

# swap_ledger: step 8, last.
swap_ledger() {
  [ "$HAVE_L" -eq 1 ] || return 0
  classify "$DE" ledger.json
  case $KIND in
    absent | file) ;;
    *)
      FAIL="cannot swap the ledger"
      return 1
      ;;
  esac
  if ! hash_file "$ST/ledger.json" || [ "$H" != "$LNEW" ]; then
    FAIL="the staged ledger changed"
    return 1
  fi
  if ! replace_with "$ST/ledger.json" "$DE/ledger.json"; then
    FAIL="cannot swap the ledger"
    return 1
  fi
  return 0
}

# journal_unchanged: the live journal is what the runner saw when it asked for
# this operation (its hash, or absent), so a journal that appeared or changed
# since then is never overwritten or removed on stale information.
journal_unchanged() {
  _j=$DE/journal.json
  if [ -e "$_j" ] || [ -L "$_j" ]; then
    [ ! -L "$_j" ] && hash_file "$_j" && [ "$H" = "$JSEEN" ]
  else
    [ "$JSEEN" = '-' ]
  fi
}

# restore_one INDEX PATH PRE: put one path back. Sets FAIL (a value-free
# reason) and fails when it cannot. RESTORED becomes put or removed.
restore_one() {
  _i=$1
  _p=$2
  _pre=$3
  RESTORED=put
  if [ "$_p" = ledger.json ]; then
    _base=$DE
    _rel=ledger.json
    _snap=$DE/snapshots/$RUN/ledger.json
    _is_ledger=1
  else
    key_path "$_p"
    _base=$BASE
    _rel=$REL
    _snap=$DE/snapshots/$RUN/$SLOT/$REL
    _is_ledger=0
  fi
  classify "$_base" "$_rel"
  _live=$KIND
  if [ "$_pre" = '-' ]; then
    case $_live in
      absent) RESTORED=removed ;;
      file)
        rm -- "$_base/$_rel" || {
          FAIL="restore $_i: cannot remove the file"
          return 1
        }
        RESTORED=removed
        ;;
      *)
        FAIL="restore $_i: the live path is not a regular file"
        return 1
        ;;
    esac
    return 0
  fi
  case $_live in
    absent | file) ;;
    *)
      FAIL="restore $_i: the live path is not a regular file"
      return 1
      ;;
  esac
  classify "$DE/snapshots/$RUN" "${_snap#"$DE/snapshots/$RUN/"}"
  if [ "$KIND" != file ] || ! hash_file "$_snap"; then
    FAIL="restore $_i: the snapshot has no copy of the file"
    return 1
  fi
  if [ "$H" != "$_pre" ]; then
    FAIL="restore $_i: the snapshot copy does not match its recorded hash"
    return 1
  fi
  # already back (a second restore): nothing to write
  if [ "$_live" = file ] && hash_file "$_base/$_rel" && [ "$H" = "$_pre" ]; then
    return 0
  fi
  if [ "$_is_ledger" -eq 1 ]; then
    if ! replace_with "$_snap" "$DE/ledger.json"; then
      FAIL="restore $_i: cannot put the ledger back"
      return 1
    fi
  else
    make_parents "$_rel" "$_base" && _mp=0 || _mp=$?
    case $_mp in
      0) ;;
      2)
        FAIL="restore $_i: cannot give the gateway account access to a new directory"
        return 1
        ;;
      *)
        FAIL="restore $_i: cannot create the directories"
        return 1
        ;;
    esac
    _tmp=$ST/restore.ign-tmp
    rm -f -- "$_tmp"
    if ! cp -- "$_snap" "$_tmp" || ! chmod 644 "$_tmp"; then
      rm -f -- "$_tmp"
      FAIL="restore $_i: cannot stage the restore copy"
      return 1
    fi
    if ! acl_file "$_tmp"; then
      rm -f -- "$_tmp"
      FAIL="restore $_i: cannot give the gateway account access to the restore copy"
      return 1
    fi
    _attempt=0
    while :; do
      if mv -f -- "$_tmp" "$_base/$_rel" 2>/dev/null; then
        break
      fi
      _attempt=$((_attempt + 1))
      if [ "$_attempt" -gt "$RETRIES" ]; then
        rm -f -- "$_tmp"
        FAIL="restore $_i: cannot move the file into place"
        return 1
      fi
      sleep 1
    done
  fi
  if ! hash_file "$_base/$_rel" || [ "$H" != "$_pre" ]; then
    FAIL="restore $_i: the restored file does not match its recorded hash"
    return 1
  fi
  return 0
}

# restore_pass WANT_LEDGER: visit the P records that are (1) or are not (0)
# the ledger.
restore_pass() {
  while IFS=$TAB read -r k a b c d; do
    if [ "$k" = P ]; then
      if { [ "$c" = ledger.json ] && [ "$1" -eq 1 ]; } || { [ "$c" != ledger.json ] && [ "$1" -eq 0 ]; }; then
        restore_one "$a" "$c" "$b" || return 1
        if [ "$RESTORED" = put ]; then
          MOVED=${MOVED:+$MOVED,}$a
        else
          DELETED=${DELETED:+$DELETED,}$a
          if [ "$c" != ledger.json ]; then
            CREATED=${CREATED:+$CREATED }$a
          fi
        fi
      fi
    fi
  done <"$WORK"
  return 0
}

op_restore() {
  check_work
  check_roots
  if ! verify_staged; then
    refuse staged "a staged file does not match the work list" "\"bad\":[$BAD]"
  fi
  if [ ! -d "$DE/snapshots/$RUN" ] || [ -L "$DE/snapshots" ] || [ -L "$DE/snapshots/$RUN" ]; then
    refuse no_snapshot "the run has no snapshot on this host"
  fi
  journal_unchanged || refuse journal_changed "the journal changed since it was read"
  CREATED=''
  _needs_coll=0
  _needs_core=0
  while IFS=$TAB read -r k a b c d; do
    if [ "$k" = P ] && [ "$b" != '-' ] && [ "$c" != ledger.json ]; then
      case $c in
        .core/*) _needs_core=1 ;;
        *) _needs_coll=1 ;;
      esac
    fi
  done <"$WORK"
  # a restore that puts a file back proves the gateway account's entry first
  # (D-G1); one that only removes files needs none
  if [ "$_needs_coll" -eq 1 ] || [ "$_needs_core" -eq 1 ]; then
    acl_gate
  fi
  if ! replace_with "$ST/journal.restoring.json" "$DE/journal.json"; then
    refuse journal "the journal could not be set to restoring"
  fi
  if [ "$_needs_coll" -eq 1 ] && ! ensure_collection; then
    FAIL="the mode collection could not be created"
    report restoring
    exit 0
  fi
  # core is never created, by a restore either. It is needed only for a
  # .core/ record with a pre-image to put back; a run that only created
  # .core/ files has nothing to restore there, and its removal is a no-op
  # (quick 261103-ell, F4). A core that exists but is not a directory fails.
  if [ "$HAVE_CORE" -eq 1 ] && ! real_dir "$CR"; then
    if [ "$_needs_core" -eq 1 ]; then
      FAIL="the core collection does not exist"
      report restoring
      exit 0
    elif [ -e "$CR" ]; then
      FAIL="the core collection is not a directory"
      report restoring
      exit 0
    fi
  fi
  # collection files first, the ledger last
  if ! restore_pass 0 || ! restore_pass 1; then
    report restoring
    exit 0
  fi
  # rmdir_up leaves a collection that is not a real directory alone
  for _i in $CREATED; do
    while IFS=$TAB read -r k a b c d; do
      if [ "$k" = P ] && [ "$a" = "$_i" ]; then
        RMWHAT="removing an emptied directory failed"
        rmdir_up "$a" "$c" || {
          report restoring
          exit 0
        }
      fi
    done <"$WORK"
  done
  report restoring
}

op_fingerprint() {
  check_work
  check_roots
  _out=''
  while IFS=$TAB read -r k a b c d; do
    if [ "$k" = P ]; then
      if [ "$c" = ledger.json ]; then
        live "$DE" ledger.json
      else
        key_path "$c"
        live "$BASE" "$REL"
      fi
      if [ "$LIVE" = '!' ]; then
        refuse not_regular "a path is not a regular file" "\"at\":$a"
      fi
      _out=${_out:+$_out,}\"$LIVE\"
    fi
  done <"$WORK"
  emit "{\"ok\":1,\"hashes\":[$_out]}"
}

# core_walk TY REL: the probe of the core key whose collection path is REL
# (ignition/TY/...), quick 261104-7cy (C5, C8). REL's folders are walked
# top-down from core/ignition to REL's parent, stopping at the first missing
# one: a symlink or anything that is not a directory is unsafe (core/ignition
# included), a folder at or below core/ignition/TY must be writable and
# searchable, core/ignition need only be searchable, and after a missing level
# the deepest existing folder must be writable and searchable. _code becomes
# core_tags_unsafe:TY or core_tags_unwritable:TY, or stays empty. _seen holds
# the folders already passed (w: writable, x: searchable), so each is checked
# at most once per probe.
core_walk() {
  _cw_ty=$1
  _cw_cur=$CR
  _cw_depth=0
  _oldifs=$IFS
  IFS=/
  set -f
  # shellcheck disable=SC2086
  set -- ${2%/*}
  set +f
  IFS=$_oldifs
  while [ $# -gt 0 ]; do
    _cw_next=$_cw_cur/$1
    shift
    _cw_depth=$((_cw_depth + 1))
    _cw_need=x
    [ "$_cw_depth" -lt 2 ] || _cw_need=w
    case $_seen in
      *"${TAB}w:$_cw_next$TAB"* | *"$TAB$_cw_need:$_cw_next$TAB"*)
        _cw_cur=$_cw_next
        continue
        ;;
    esac
    if [ -L "$_cw_next" ]; then
      _code=core_tags_unsafe:$_cw_ty
      return 0
    elif [ -d "$_cw_next" ]; then
      if [ ! -x "$_cw_next" ] || { [ "$_cw_need" = w ] && [ ! -w "$_cw_next" ]; }; then
        _code=core_tags_unwritable:$_cw_ty
        return 0
      fi
      _seen=$_seen$TAB$_cw_need:$_cw_next$TAB
      _cw_cur=$_cw_next
    elif [ -e "$_cw_next" ]; then
      _code=core_tags_unsafe:$_cw_ty
      return 0
    else
      case $_seen in
        *"${TAB}w:$_cw_cur$TAB"*) return 0 ;;
      esac
      if [ -w "$_cw_cur" ] && [ -x "$_cw_cur" ]; then
        _seen=$_seen${TAB}w:$_cw_cur$TAB
      else
        _code=core_tags_unwritable:$_cw_ty
      fi
      return 0
    fi
  done
  return 0
}

op_probe() {
  check_work
  check_roots
  _problems=''
  _add() {
    _problems=${_problems:+$_problems,}\"$1\"
  }
  if [ -L "$CO" ]; then
    _add coll_symlink
  elif [ -d "$CO" ]; then
    [ -w "$CO" ] || _add coll_unwritable
  elif [ -e "$CO" ]; then
    _add coll_not_dir
  else
    _res=${CO%/*}
    if [ -d "$_res" ] && [ ! -L "$_res" ]; then
      [ -w "$_res" ] || _add resources_unwritable
    else
      _add resources_missing
    fi
  fi
  # quick 261102-cef (P10): a run that touches core (its .core/ keys are the
  # P records) needs core as a real directory, and each touched core key's
  # folders pass core_walk (quick 261104-7cy, C5, C8), one code per tag type.
  # Nothing is created.
  if [ "$HAVE_CORE" -eq 1 ]; then
    if [ -L "$CR" ]; then
      _add core_symlink
    elif [ -d "$CR" ]; then
      _seen=''
      for _ty in tag-definition tag-type-definition; do
        _code=''
        while IFS=$TAB read -r k a b c d; do
          case $k:$c in
            P:.core/ignition/"$_ty"/*) core_walk "$_ty" "${c#.core/}" ;;
          esac
          [ -z "$_code" ] || break
        done <"$WORK"
        [ -z "$_code" ] || _add "$_code"
      done
    elif [ -e "$CR" ]; then
      _add core_not_dir
    else
      _add core_missing
    fi
  fi
  # D-G1: a gateway account that is neither root nor this one needs its entry
  # on what a run writes; prove the step can work, in this call's own
  # directory, never in a collection
  gateway_account
  if [ "$ACL" -eq 1 ] && ! acl_ready; then
    _add "$ACLERR"
  fi
  _ok=1
  for _d in "${DE%/*/*}" "${DE%/*}" "$DE"; do
    if [ -L "$_d" ]; then
      _add deploy_symlink
      _ok=0
      break
    elif [ -d "$_d" ]; then
      :
    elif [ -e "$_d" ]; then
      _add deploy_not_dir
      _ok=0
      break
    elif ! mkdir -- "$_d" 2>/dev/null; then
      _add deploy_uncreatable
      _ok=0
      break
    fi
  done
  if [ "$_ok" -eq 1 ]; then
    _pf=$DE/probe-$$.tmp
    rm -f -- "$_pf"
    if (
      set -C
      : >"$_pf"
    ) 2>/dev/null; then
      rm -f -- "$_pf"
    else
      _add deploy_unwritable
    fi
  fi
  emit "{\"ok\":1,\"problems\":[$_problems]}"
}

op_finalize() {
  check_work
  check_roots
  [ -n "$RECDOC" ] || refuse bad_work "the work list names no record"
  if ! verify_staged; then
    refuse staged "a staged file does not match the work list" "\"bad\":[$BAD]"
  fi
  if [ ! -d "$DE/snapshots/$RUN" ] || [ -L "$DE/snapshots" ] || [ -L "$DE/snapshots/$RUN" ]; then
    refuse no_snapshot "the run has no snapshot on this host"
  fi
  journal_unchanged || refuse journal_changed "the journal changed since it was read"
  if ! replace_with "$ST/$RECDOC" "$DE/snapshots/$RUN/record.json"; then
    refuse record "the run record could not be installed"
  fi
  if [ "$JSEEN" != '-' ]; then
    rm -f -- "$DE/journal.json" || refuse journal "the journal could not be removed"
  fi
  if [ -d "$DE/staging" ] && [ ! -L "$DE/staging" ]; then
    rm -rf -- "$DE/staging/$RUN" || refuse staging "the staging directory could not be removed"
  fi
  emit '{"ok":1}'
}

op_discard() {
  check_work
  check_roots
  journal_unchanged || refuse journal_changed "the journal changed since it was read"
  if [ -d "$DE/snapshots" ] && [ ! -L "$DE/snapshots" ]; then
    rm -rf -- "$DE/snapshots/$RUN" || refuse snapshot "the snapshot could not be removed"
  fi
  if [ -d "$DE/staging" ] && [ ! -L "$DE/staging" ]; then
    rm -rf -- "$DE/staging/$RUN" || refuse staging "the staging directory could not be removed"
  fi
  if [ "$JSEEN" != '-' ]; then
    rm -f -- "$DE/journal.json" || refuse journal "the journal could not be removed"
  fi
  emit '{"ok":1}'
}

# mirror_check_one: refuse code for BASE/REL kind KIND of a mirror entry AT.
# (name of the entry, as W<i> or X<i>, in the refusal's "at".)
mirror_kind_refusal() {
  case $KIND in
    symlink) refuse symlink "a path is or is below a symlink" "\"at\":\"$1\"" ;;
    unsafe) refuse not_regular "a path is not a regular file or has a file where a directory must be" "\"at\":\"$1\"" ;;
  esac
}

# mirror_precheck: everything that can be refused is refused before the first
# write, as the per-file path did: the resources directories, the collection,
# every delete target, every write target and every staged copy.
mirror_precheck() {
  _res=${CO%/*}
  _cfg=${_res%/*}
  for _d in "$_cfg" "$_res"; do
    if [ -L "$_d" ]; then
      refuse symlink "config/resources is or is below a symlink" "\"at\":\"R\""
    fi
    [ -d "$_d" ] || refuse resources "config/resources is not a directory"
  done
  if [ -L "$CO" ]; then
    refuse symlink "the mode collection is a symlink" "\"at\":\"C\""
  fi
  if [ -e "$CO" ] && [ ! -d "$CO" ]; then
    refuse coll_not_dir "the mode collection is not a directory"
  fi
  while IFS=$TAB read -r k a b c d; do
    case $k in
      X)
        classify "$CO" "$b"
        mirror_kind_refusal "X$a"
        [ "$KIND" = file ] || refuse not_file "a delete target is not a regular file" "\"at\":\"X$a\""
        ;;
      W)
        classify "$CO" "$d"
        mirror_kind_refusal "W$a"
        [ "$KIND" != dir ] || refuse is_dir "a write target is a directory" "\"at\":\"W$a\""
        ;;
    esac
  done <"$WORK"
  if ! verify_staged; then
    # the staged copies that failed are removed from the staging root, only
    # regular files with no symlink above them, as the per-file path did
    _removed=0
    while IFS=$TAB read -r k a b c d; do
      if [ "$k" = W ]; then
        classify "$SRCDIR" "$d"
        if [ "$KIND" = file ] && rm -f -- "$SRCDIR/$d"; then
          _removed=$((_removed + 1))
        fi
      fi
    done <"$WORK"
    refuse staged "a staged copy does not match the work list" "\"bad\":[$BAD],\"removed\":$_removed"
  fi
}

# mirror_deletes: the delete set, then the directories it emptied.
mirror_deletes() {
  while IFS=$TAB read -r k a b c d; do
    if [ "$k" = X ]; then
      classify "$CO" "$b"
      if [ "$KIND" != file ]; then
        FAIL="delete $a: the target is no longer a regular file"
        return 1
      fi
      if ! rm -- "$CO/$b"; then
        FAIL="delete $a: cannot delete the file"
        return 1
      fi
      DELETED=${DELETED:+$DELETED,}$a
    fi
  done <"$WORK"
  while IFS=$TAB read -r k a b c d; do
    if [ "$k" = X ]; then
      RMWHAT="delete $a"
      rmdir_up "$a" "$b" || return 1
    fi
  done <"$WORK"
  return 0
}

op_mirror() {
  check_work
  check_roots
  srcdir
  mirror_precheck
  acl_gate
  if ! ensure_collection; then
    refuse resources "the mode collection could not be created"
  fi
  if moves && mirror_deletes; then
    :
  fi
  emit "{\"ok\":1,\"moved\":[$MOVED],\"deleted\":[$DELETED],\"dirs\":[$DIRS],\"fail\":$(fail_json)}"
}

op_verify() {
  check_work
  check_roots
  if ! verify_staged; then
    refuse staged "a staged file does not match the work list" "\"bad\":[$BAD]"
  fi
  emit '{"ok":1}'
}

op_unstage() {
  check_work
  check_roots
  if [ -e "$DE/staging" ] || [ -L "$DE/staging" ]; then
    real_dir "$DE/staging" || refuse unsafe "the staging area is not a real directory"
    rm -rf -- "$DE/staging/$RUN"
  fi
  emit '{"ok":1}'
}

op_commit() {
  check_work
  check_roots
  srcdir
  # read-only: the staged files are what the list says
  if ! verify_staged; then
    refuse staged "a staged file does not match the work list" "\"bad\":[$BAD]"
  fi
  # 0. the gateway account's entry can be given (D-G1), before any write
  acl_gate
  # 1. the journal, exclusively; an existing one refuses
  create_journal "$ST/journal.snapshotting.json" && _created=0 || _created=$?
  case $_created in
    0) ;;
    1) refuse journal_present "a journal of another run is in place" ;;
    *) refuse journal "the journal could not be created" ;;
  esac
  # 2. every touched path against its pre-image
  if ! stale_check; then
    abort_before_move
    report snapshotting
    exit 0
  fi
  # 3. snapshot
  snapshot_all && _snap=0 || _snap=$?
  case $_snap in
    0) ;;
    1)
      STALE=$SNAPBAD
      abort_before_move
      report snapshotting
      exit 0
      ;;
    *)
      abort_before_move
      refuse snapshot "the snapshot could not be made"
      ;;
  esac
  # 4. the record, at state applying
  if [ -e "$DE/snapshots/$RUN/record.json" ] || ! cp -- "$ST/record.applying.json" "$DE/snapshots/$RUN/record.json" ||
    ! chmod 600 "$DE/snapshots/$RUN/record.json"; then
    abort_before_move
    refuse record "the run record could not be written"
  fi
  # 5. phase ready, then writing
  if ! replace_with "$ST/journal.ready.json" "$DE/journal.json"; then
    abort_before_move
    refuse journal "the journal could not be advanced"
  fi
  if ! replace_with "$ST/journal.writing.json" "$DE/journal.json"; then
    abort_before_move
    refuse journal "the journal could not be advanced"
  fi
  if ! ensure_collection; then
    FAIL="the mode collection could not be created"
    report writing
    exit 0
  fi
  # 6. move each staged file over its target
  if ! moves; then
    report writing
    exit 0
  fi
  # 7. the delete set, then the directories it emptied
  if ! deletes; then
    report writing
    exit 0
  fi
  # 8. the ledger, last
  if ! swap_ledger; then
    report writing
    exit 0
  fi
  # 9. phase written
  if ! replace_with "$ST/journal.written.json" "$DE/journal.json"; then
    FAIL="cannot write journal phase written"
    report writing
    exit 0
  fi
  report written
}

case $OP in
  commit) op_commit ;;
  restore) op_restore ;;
  mirror) op_mirror ;;
  fingerprint) op_fingerprint ;;
  probe) op_probe ;;
  finalize) op_finalize ;;
  discard) op_discard ;;
  verify) op_verify ;;
  unstage) op_unstage ;;
  *) refuse bad_op "this script does not know the operation" ;;
esac
