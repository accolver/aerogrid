# Desktop CI failure on ae54f55

The GNOME job runs the KWin tests. Running each Node suite separately
reproduced four retry failures and two gesture failures. The extracted QML
fixtures omitted production overlay helpers and the tile fault setup no
longer had an attached tile. Commit a95f697 loads the helpers, limits the
extracted snippet and restores the tile precondition. Production QML is
unchanged. All 99 cases passed locally. Hosted confirmation remains pending.
